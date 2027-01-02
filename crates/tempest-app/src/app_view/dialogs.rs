//! Worktree dialogs (new, rename, archive) and the sidebar's context menu.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::channel::oneshot;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::{
    AnyElement, App, Context, Div, Entity, FocusHandle, Focusable as _, IntoElement, KeyBinding,
    MouseButton, Pixels, Point, SharedString, Window, actions, anchored, deferred, div, img,
    prelude::*, px,
};
use tempest_core::config::{
    AutomaticHosts, IssueTracker, LinearRepoConfig, LinearTicketScope, PerTracker, RepoSettings,
};
use tempest_core::fan_out::{
    MAX_CONTESTANTS, MIN_CONTESTANTS, WorktreeIdentity, effective_agent_cap,
};
use tempest_core::issue::LinkedIssue;
use tempest_core::repo_sources::{self, CloneRequest, GithubRepo};
use tempest_core::scripts::{
    CustomScriptDraft, draft_has_script, draft_is_empty, kept_script_path, upsert_custom_script,
};
use tempest_core::types::{
    AgentKind, SUBMODULE_COMMITS, ScriptOutputBehavior, UNCOMMITTED_CHANGES, VcsType,
};
use tempest_core::vcs::{
    BranchAt, BranchOption, DIRTY_WORKTREE_ERROR, SUBMODULE_COMMITS_ERROR, SubmoduleWork, VcsError,
};
use tempest_core::worktree::{
    ArchiveScript, NotArchived, SourceRepo, UnsavedWork, Worktree, holds,
};
use tempest_core::worktree_titles::TitleSource;

use super::AppView;
use super::core::AppCore;
use super::fan_out::{KeepContext, KeepDeleteCandidate};
use super::host_repos::HeldRoom;
use crate::palette::ScriptChoice;
use crate::theme;

static NEXT_DIALOG_ID: AtomicU64 = AtomicU64::new(1);

pub(super) const ABOUT_URL: &str = "https://gotempest.net";
pub(super) const ABOUT_URL_DISPLAY: &str = "gotempest.net";

actions!(about_dialog, [AboutFocusNext, AboutFocusPrev]);

/// The key context of the About modal, so Tab and Shift-Tab cycle strictly
/// between its own controls instead of escaping to elements behind it.
pub(crate) const ABOUT_KEY_CONTEXT: &str = "AboutDialog";

pub(crate) fn about_key_bindings() -> Vec<KeyBinding> {
    let context = Some(ABOUT_KEY_CONTEXT);
    vec![
        KeyBinding::new("tab", AboutFocusNext, context),
        KeyBinding::new("shift-tab", AboutFocusPrev, context),
    ]
}

/// State for the About Tempest modal, kept separate from `self.dialog` so
/// opening it never clobbers an active form or in-flight submission.
pub(super) struct AboutModal {
    previous_focus: Option<FocusHandle>,
    pub(super) focus: FocusHandle,
    pub(super) url_focus: FocusHandle,
    pub(super) close_focus: FocusHandle,
}

fn format_about_version(version: &str, channel: &str) -> String {
    if channel == "stable" {
        format!("Version {version}")
    } else {
        format!("Version {version} ({channel})")
    }
}

pub(super) fn about_version() -> String {
    format_about_version(env!("CARGO_PKG_VERSION"), tempest_core::config::CHANNEL)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ArchiveBranchState {
    /// Waiting for the VCS to report whether this worktree has a deletable
    /// branch or bookmark.
    Pending,
    /// VCS answered: `Some` if deletable, `None` if there is none or it is
    /// protected. It is only deleted if it is still where it was found here.
    Ready(Option<BranchAt>),
}

/// One parameter row in the in-place custom script editor.
pub(super) struct ScriptParameterRow {
    pub display_name: Entity<InputState>,
    pub name: Entity<InputState>,
}

/// The executable target of a script editor draft, compared by value to detect
/// whether the draft changed after a Test Run was launched (including via
/// programmatic updates such as Browse…).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LaunchedTarget {
    pub from_file: bool,
    pub target: String,
}

/// Live status of a custom script's Test Run in the Run pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TestRunState {
    Starting { worktree: String, tab_id: String, launched: LaunchedTarget },
    Running { worktree: String, tab_id: String, launched: LaunchedTarget, stop_requested: bool },
    Stopped,
    Finished { exit_code: u32 },
    Failed(String),
}

/// In-place editor for adding or editing a custom script inside Manage Scripts.
pub(super) struct ScriptEditorState {
    /// `None` when adding a new script, `Some(id)` when editing an existing one in place.
    pub editing_id: Option<String>,
    pub name: Entity<InputState>,
    pub from_file: bool,
    pub command: Entity<TextareaState>,
    pub file: Entity<InputState>,
    pub parameters: Vec<ScriptParameterRow>,
    pub output_behavior: ScriptOutputBehavior,
    pub error: Option<String>,
    pub test_run: Option<TestRunState>,
}

/// Base commit option in the "Run with Several Agents" dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FanOutBaseChoice {
    Trunk,
    CurrentHead,
    Branch,
}

/// One contestant row in the "Run with Several Agents" dialog.
pub(super) struct FanOutContestantRow {
    pub agent: AgentKind,
    pub model: Entity<InputState>,
    pub effort: Entity<InputState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NewWorktreeMode {
    Blank,
    Issue,
    /// From an issue in Linear or ptrack (`TEM-9`).
    Tracker(IssueTracker),
    Pr,
    /// A Claude Code Cloud session.
    Cloud,
}

#[derive(Default)]
pub(super) enum IssuePickerState {
    #[default]
    Idle,
    Loading,
    Ready(Vec<tempest_core::issue::IssueSummary>),
    Error(String),
}

pub(super) struct NewWorktreeFrom {
    pub mode: NewWorktreeMode,
    pub source_ref: Entity<InputState>,
    /// Open GitHub issues, for From Issue.
    pub issues: IssuePickerState,
    /// Open issues in each tracker, for From Linear and From ptrack.
    pub tracker_issues: Box<PerTracker<IssuePickerState>>,
    pub start_agent: bool,
    pub agent_kind: tempest_core::types::PaneTabKind,
    /// Where a blank worktree is made, when there is a host it could go to.
    pub place: Option<super::host_repos::PlaceState>,
    /// What a cloud session is to do, and where in the cloud.
    pub cloud_prompt: Entity<TextareaState>,
    pub cloud_environments: Box<super::cloud_worktrees::CloudEnvironments>,
}

impl NewWorktreeFrom {
    /// The issue picker shown in `mode`, if it has one.
    pub(super) fn picker_mut(&mut self, mode: NewWorktreeMode) -> Option<&mut IssuePickerState> {
        match mode {
            NewWorktreeMode::Issue => Some(&mut self.issues),
            NewWorktreeMode::Tracker(tracker) => Some(&mut self.tracker_issues[tracker]),
            NewWorktreeMode::Blank | NewWorktreeMode::Pr | NewWorktreeMode::Cloud => None,
        }
    }
}

/// What the user is told of a worktree that is kept after all, where no
/// dialog is there to ask.
fn kept_notice(worktree: &Worktree, reason: &NotArchived) -> String {
    match reason {
        NotArchived::WouldLoseWork { why, .. } => format!(
            "{} was not archived after all: {why}.{} Look through it, then archive it from the sidebar.",
            worktree.label(),
            reason.script_hint(),
        ),
        NotArchived::HoldsOthers { why, .. } => why.clone(),
        NotArchived::Failed { error, .. } => error.0.clone(),
    }
}

/// Why a worktree with unsaved edits in the built-in editor is not removed.
pub(super) fn unsaved_editors_error(deleting: bool) -> String {
    let remove = if deleting { "delete" } else { "archive" };
    format!(
        "Cannot {remove} this worktree while it has unsaved editor changes. Save or close them first."
    )
}

/// How archiving a worktree ended. Nothing comes of it (`Canceled`) if it was
/// not begun.
pub(super) type ArchiveEnd = oneshot::Receiver<Result<(), NotArchived>>;

struct ArchiveOutcome {
    repo_id: String,
    worktrees: Vec<Worktree>,
    archived: tempest_core::worktree::ArchivedWorktree,
    ticket_warning: Option<String>,
    /// A ticket moved to Done.
    done_ticket: Option<LinkedIssue>,
}

/// Inputs for one tracker's settings in Repository Settings.
pub(super) struct LinearRepoInputs {
    pub team_key: Entity<InputState>,
    pub label: Entity<InputState>,
    pub available_status: Entity<InputState>,
    pub in_progress_status: Entity<InputState>,
    pub done_status: Entity<InputState>,
    pub extra_prompt: Entity<TextareaState>,
}

impl LinearRepoInputs {
    /// `config` with what is typed here.
    fn read(&self, config: Option<LinearRepoConfig>, cx: &App) -> LinearRepoConfig {
        let typed = |input: &Entity<InputState>| Some(input.read(cx).value().to_string());
        LinearRepoConfig {
            team_key: typed(&self.team_key),
            label: typed(&self.label),
            available_status: typed(&self.available_status),
            in_progress_status: typed(&self.in_progress_status),
            done_status: typed(&self.done_status),
            extra_prompt: Some(self.extra_prompt.read(cx).value().to_string()),
            ..config.unwrap_or_default()
        }
    }
}

/// Where a clone is put, and with which tool.
pub(super) struct CloneTo {
    /// Empty means `~/tempest/repos/<its name>`.
    pub path: Entity<InputState>,
    pub with_jj: bool,
    /// With jj: keep a `.git` beside `.jj`, for tools that want one.
    pub colocate: bool,
}

/// The user's repositories on GitHub, to pick from in Clone Repository.
#[derive(Default)]
pub(super) struct GithubRepoPicker {
    /// `None` while GitHub is asked, `Err` with the reason when it could not be.
    listed: Option<Result<Vec<GithubRepo>, String>>,
    /// The one ↑ and ↓ are at, by its `owner/repo`.
    at: Option<String>,
    scroll: gpui_kit::ScrollHandle,
}

impl GithubRepoPicker {
    /// The most shown at once; typing narrows them.
    const SHOWN: usize = 50;

    /// Those that match what is typed, as shown.
    fn shown(&self, typed: &str) -> Vec<&GithubRepo> {
        let Some(Ok(repos)) = &self.listed else {
            return Vec::new();
        };
        let mut shown = repo_sources::filter_github_repos(repos, typed);
        shown.truncate(Self::SHOWN);
        shown
    }
}

pub(super) enum Dialog {
    New {
        repo: SourceRepo,
        name: Entity<InputState>,
        branch: Entity<InputState>,
        /// Branches that already exist, to tell "existing" from "new".
        branches: Vec<BranchOption>,
        /// Whether branches only on a remote are suggested too.
        show_remote: bool,
        from: NewWorktreeFrom,
    },
    /// What the worktree is called in the sidebar.
    Title { worktree: Worktree, title: Entity<InputState> },
    /// The worktree's own name, and with it its directory.
    Rename { worktree: Worktree, name: Entity<InputState> },
    Archive {
        worktree: Worktree,
        vcs: VcsType,
        /// The branch (Git) or local bookmark (Jujutsu) that may be deleted
        /// with the worktree, once the VCS answers.
        branch: ArchiveBranchState,
        /// Checked by default; only takes effect when `branch` is `Ready(Some(_))`.
        delete_branch: bool,
        /// Whether it has uncommitted changes, found together with `branch`.
        /// `None` when that could not be told. "Keep this one" looks before it
        /// asks. The dialog says what was found, so archiving from it agrees to
        /// lose that, and nothing that turns up later.
        uncommitted: Option<bool>,
        /// As `uncommitted`, whether a submodule or other repository in it has
        /// commits or stashes that are on no remote branch.
        submodules: Option<bool>,
        /// Asked from the Worktree Manager or Compare Agent Runs, which calls it deleting.
        deleting: bool,
        /// True when opened by "Keep this one" from Compare Agent Runs, so
        /// submit enforces busy-agent, unsaved-editor, clean-unless-confirmed,
        /// and worktree-identity checks even for the last clean sibling.
        from_keep: bool,
        /// Recorded filesystem identity of the contestant worktree being
        /// deleted from "Keep this one", so a reused path is never removed.
        expected_identity: Option<WorktreeIdentity>,
        /// Run, winner identity, and operation generation for "Keep this one"
        /// so stale queues never cross run switches or outlive a missing winner.
        keep_context: Option<KeepContext>,
        /// Shown when "Keep this one" offers to delete a worktree with something
        /// that would be lost (or where that could not be checked), and when that
        /// turned up after archiving began. Requires explicit confirmation.
        dirty_warning: Option<String>,
        /// Must be checked before deleting when `dirty_warning` is `Some`.
        dirty_confirmed: bool,
        /// `Skip` once the archive was stopped after its script had run:
        /// confirming goes on from there.
        script: ArchiveScript,
        /// Remaining sibling worktrees queued by "Keep this one" after this dialog.
        keep_queue: Vec<KeepDeleteCandidate>,
    },
    /// Archive (delete) a Git worktree on an SSH host, matching [`Dialog::Archive`].
    ArchiveHost {
        folder: tempest_core::hosts::HostFolder,
        worktree_path: String,
        repo: String,
        bound: super::host_repos::BoundHcRunner,
        open_terminals: usize,
        probe: HostArchiveProbe,
        delete_branch: bool,
    },
    /// A repository's settings, edited in a copy until saved. Two dialogs
    /// share it: Run → Manage Scripts… (`scripts`) shows only the scripts
    /// Run Script offers; Repository Settings… shows everything else.
    RepoSettings {
        repo: SourceRepo,
        /// Opened as Manage Scripts rather than Repository Settings.
        scripts: bool,
        draft: Box<RepoSettings>,
        prepare: Entity<TextareaState>,
        archive: Entity<TextareaState>,
        /// The tracker whose settings are shown, and which the repository
        /// uses once this is saved. The other's are kept.
        tracker: IssueTracker,
        tracker_inputs: Box<PerTracker<LinearRepoInputs>>,
        /// In-place editor for adding or editing a custom script, when open.
        script_editor: Option<Box<ScriptEditorState>>,
        /// Scroll state for the dialog body so opening the script editor brings it into view.
        scroll: gpui_kit::ScrollHandle,
        /// The scripts the repository's build files declare, by where
        /// they are from: found once the dialog is open.
        declared: Vec<(&'static str, String)>,
    },
    /// A repository to clone: where from, and where to.
    Clone {
        /// `owner/repo` on GitHub, or an address.
        url: Entity<InputState>,
        repos: GithubRepoPicker,
        to: CloneTo,
    },
    /// A repository to make on GitHub, and clone.
    CreateRepo {
        /// `name`, or `organization/name`.
        name: Entity<InputState>,
        private: bool,
        to: CloneTo,
    },
    /// Another machine to add: how ssh reaches it.
    AddHost {
        target: Entity<InputState>,
        /// The host aliases of `~/.ssh/config`, to pick from.
        aliases: Vec<String>,
        /// The machine has no herdr-core, or one too old: confirming
        /// copies it there.
        install: bool,
    },
    /// A folder on a host to work in, and the folders in the one typed.
    AddHostFolder {
        machine: String,
        path: Entity<InputState>,
        folders: super::host_folder_picker::HostFolderList,
    },
    /// Forward a loopback TCP port from a host worktree's SSH host to this Mac.
    ForwardHostPort {
        machine: String,
        worktree: String,
        port_input: Entity<InputState>,
        open_in_browser: bool,
    },
    /// A new worktree of a repository on a host (its main checkout there).
    NewHostWorktree {
        machine: String,
        repo: String,
        name: Entity<InputState>,
        branch: Entity<InputState>,
    },
    /// Move a local Git worktree's work to a linked repository on an SSH host.
    MoveToHost(Box<super::move_to_host::MoveToHostDialogState>),
    /// Ask whether to continue a moved agent session on an SSH host without oMLX
    /// after attempting to launch it through oMLX on that host failed.
    ConfirmContinueWithoutOmlx(Box<super::move_to_host::FailedOmlxMoveFallback>),
    /// The address of an existing pull request, to make it the worktree's.
    LinkPr { worktree: String, url: Entity<InputState> },
    /// The number of a pull request of this repository (or one named in
    /// full), to check out into a worktree for review.
    ReviewPr { repo_id: String, number: Entity<InputState> },
    /// The first run: where worktrees go, and which tools were found.
    Onboarding {
        root: Entity<InputState>,
        /// Each program, whether it was found, and whether it can be done without.
        programs: Vec<(&'static str, bool, bool)>,
    },
    /// The values of a script's parameters, before it runs.
    ScriptParameters {
        worktree: String,
        choice: crate::palette::ScriptChoice,
        values: Vec<Entity<InputState>>,
    },
    /// A new file or folder in a directory of the file tree.
    NewEntry { dir: String, folder: bool, name: Entity<InputState> },
    OpenPr {
        worktree: Worktree,
        vcs: VcsType,
        /// jj: the bookmark the pull request is opened from.
        bookmark: Entity<InputState>,
        title: Entity<InputState>,
        body: Entity<TextareaState>,
        draft: bool,
        /// Changes that are not committed, and so will not be in it.
        uncommitted: usize,
    },
    /// Run one prompt across two to five coding agents in sibling worktrees.
    FanOut {
        repo: SourceRepo,
        prompt: Entity<TextareaState>,
        name: Entity<InputState>,
        base_choice: FanOutBaseChoice,
        branch: Entity<InputState>,
        branches: Vec<String>,
        current_worktree: Option<Worktree>,
        contestants: Vec<FanOutContestantRow>,
        scroll: gpui_kit::ScrollHandle,
    },
    /// Shown when clicking a repository's auto-pickup toggle before
    /// automatic pickup has been configured for that repository.
    LinearAutoNotConfigured { repo: SourceRepo },
}

pub(super) struct DialogState {
    pub id: u64,
    pub focus: FocusHandle,
    pub dialog: Dialog,
    pub error: Option<String>,
    pub busy: bool,
    /// ID of a custom script whose file should be opened in the editor once
    /// the repository's settings are validated and saved.
    pub then_edit_script_id: Option<String>,
}

/// Result of probing an SSH host worktree before archiving it.
pub(super) enum HostArchiveProbe {
    Pending,
    Ready {
        by_git: String,
        branch: Option<tempest_core::vcs::BranchAt>,
        dirty: Result<usize, String>,
        work: Option<tempest_core::vcs::SubmoduleWork>,
    },
}

/// The menu shown by right-clicking a worktree.
pub(super) struct ContextMenu {
    pub position: Point<Pixels>,
    pub worktree: Worktree,
}

/// What New Worktree says of an issue that is not from the tab it was typed in.
pub(super) fn in_another_tab(tracker: Option<IssueTracker>) -> String {
    let (source, tab) = match tracker {
        Some(tracker) => (tracker.name(), tracker.name()),
        None => ("GitHub", "Issue"),
    };
    format!("That looks like a {source} issue — switch to From {tab}.")
}

/// The characters a worktree name may not contain, as in tempest2.
fn invalid_name(name: &str) -> bool {
    name.is_empty() || name.chars().any(|c| "/\\:*?\"<>|. ".contains(c))
}

impl AppView {
    pub(super) fn open_dialog(
        &mut self,
        dialog: Dialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut focused_child = false;
        let input = match &dialog {
            Dialog::New { name, branch, from, .. } => {
                self.submit_on_enter(branch, window, cx);
                self.submit_on_enter(&from.source_ref, window, cx);
                Some(name.clone())
            }
            Dialog::Title { title, .. } => Some(title.clone()),
            Dialog::Rename { name, .. } => Some(name.clone()),
            Dialog::NewEntry { name, .. } => Some(name.clone()),
            Dialog::Onboarding { root, .. } => Some(root.clone()),
            Dialog::LinkPr { url, .. } => Some(url.clone()),
            Dialog::AddHost { target, .. } => Some(target.clone()),
            Dialog::AddHostFolder { path, .. } => Some(path.clone()),
            Dialog::ForwardHostPort { port_input, .. } => Some(port_input.clone()),
            Dialog::NewHostWorktree { name, branch, .. } => {
                self.submit_on_enter(branch, window, cx);
                Some(name.clone())
            }
            Dialog::MoveToHost(_) | Dialog::ConfirmContinueWithoutOmlx(_) => None,
            Dialog::ReviewPr { number, .. } => Some(number.clone()),
            Dialog::Clone { url, to, .. } => {
                self.submit_on_enter(&to.path, window, cx);
                // Not submitted by the field itself: Return there may be for
                // the repository ↑ and ↓ are at (`github_repo_key`).
                cx.subscribe(url, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.leave_github_repos(cx);
                    }
                })
                .detach();
                url.update(cx, |input, cx| input.focus(window, cx));
                focused_child = true;
                None
            }
            Dialog::CreateRepo { name, to, .. } => {
                self.submit_on_enter(&to.path, window, cx);
                Some(name.clone())
            }
            Dialog::RepoSettings { .. } => None,
            Dialog::LinearAutoNotConfigured { .. } => None,
            Dialog::ScriptParameters { values, .. } => {
                for value in values.iter().skip(1) {
                    self.submit_on_enter(value, window, cx);
                }
                values.first().cloned()
            }
            Dialog::Archive { .. } | Dialog::ArchiveHost { .. } => None,
            Dialog::OpenPr { bookmark, title, .. } => {
                self.submit_on_enter(bookmark, window, cx);
                Some(title.clone())
            }
            Dialog::FanOut { prompt, .. } => {
                prompt.update(cx, |textarea, cx| textarea.focus(window, cx));
                focused_child = true;
                None
            }
        };
        let focus = cx.focus_handle();
        match input {
            Some(input) => {
                self.submit_on_enter(&input, window, cx);
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            None if !focused_child => focus.focus(window, cx),
            None => {}
        }
        self.clear_sidebar_menus();
        self.keep_worktree_of_dialog(cx);
        self.dialog = Some(DialogState {
            id: NEXT_DIALOG_ID.fetch_add(1, Ordering::Relaxed),
            focus,
            dialog,
            error: None,
            busy: false,
            then_edit_script_id: None,
        });
        cx.notify();
    }

    fn submit_on_enter(
        &mut self,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => this.submit_dialog(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        })
        .detach();
    }

    /// The dialog goes away. If it had begun to archive a worktree and was
    /// stopped, the worktree stays, and gets its tabs back.
    fn keep_worktree_of_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some(DialogState { busy: false, dialog: Dialog::Archive { worktree, .. }, .. }) =
            &self.dialog
        {
            let path = worktree.path.clone();
            self.core.update(cx, |core, cx| core.put_worktree_back(&path, cx));
        }
    }

    pub(super) fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Keep destructive teardown modal while busy so the user cannot dismiss
        // it and edit the sibling worktree while its archive/removal is running.
        if matches!(
            &self.dialog,
            Some(DialogState { busy: true, dialog: Dialog::Archive { from_keep: true, .. }, .. })
        ) {
            return;
        }
        if self.dialog.is_some() {
            self.keep_worktree_of_dialog(cx);
            self.dialog = None;
            if self.settings_open {
                self.focus.focus(window, cx);
            } else {
                self.focus_current_tab(window, cx);
            }
            cx.notify();
        }
    }

    /// Handle keys while a modal dialog is open. Returns `true` when the key
    /// was consumed and should not propagate to the focused input.
    pub(super) fn dialog_key(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let modifiers = event.keystroke.modifiers;
        let plain = !modifiers.platform && !modifiers.control && !modifiers.alt && !modifiers.shift;
        if plain && self.github_repo_key(event.keystroke.key.as_str(), window, cx) {
            return true;
        }
        match event.keystroke.key.as_str() {
            "tab" if !modifiers.platform && !modifiers.control && !modifiers.alt => {
                // In Add a Folder's path field, Tab completes a folder's name.
                if !modifiers.shift && self.complete_host_folder(window, cx) {
                    return true;
                }
                // Keep Tab / Shift-Tab traversal trapped inside the open modal dialog.
                if let Some(dialog_focus) = self.dialog.as_ref().map(|state| state.focus.clone()) {
                    for _ in 0..64 {
                        if modifiers.shift {
                            window.focus_prev(cx);
                        } else {
                            window.focus_next(cx);
                        }
                        if dialog_focus.contains_focused(window, cx) {
                            return true;
                        }
                    }
                    dialog_focus.focus(window, cx);
                    return true;
                }
                false
            }
            "escape" => {
                if let Some(DialogState {
                    focus,
                    busy,
                    dialog: Dialog::RepoSettings { script_editor, .. },
                    ..
                }) = &mut self.dialog
                    && script_editor.is_some()
                {
                    if *busy {
                        return true;
                    }
                    let focus = focus.clone();
                    *script_editor = None;
                    focus.focus(window, cx);
                    cx.notify();
                    return true;
                }
                self.close_dialog(window, cx);
                true
            }
            "s" if tempest_ui::keys::command_held(&modifiers)
                && (!cfg!(target_os = "macos") || !modifiers.control)
                && !modifiers.alt
                && !modifiers.shift =>
            {
                if matches!(
                    &self.dialog,
                    Some(DialogState {
                        busy: false,
                        dialog: Dialog::RepoSettings { script_editor: Some(_), .. },
                        ..
                    })
                ) {
                    self.commit_custom_script(window, cx);
                    return true;
                }
                false
            }
            "enter" if plain => {
                // Multi-line textareas need Enter for newlines.
                if self.dialog_textarea_focused(window, cx) {
                    return false;
                }
                if let Some(DialogState {
                    focus,
                    dialog: Dialog::RepoSettings { script_editor, .. },
                    ..
                }) = &self.dialog
                {
                    // Inside Repository Settings, only commit or submit on Return
                    // when a single-line script field (or the dialog container
                    // itself) is focused — never override a focused button or checkbox.
                    if let Some(editor) = script_editor {
                        if script_editor_input_focused(editor, window, cx) {
                            self.commit_custom_script(window, cx);
                            return true;
                        }
                        return false;
                    }
                    if focus.is_focused(window) {
                        self.submit_dialog(window, cx);
                        return true;
                    }
                    return false;
                }
                if let Some(DialogState {
                    focus,
                    dialog: Dialog::FanOut { name, branch, contestants, .. },
                    ..
                }) = &self.dialog
                {
                    // Inside the fan-out dialog, only submit on Return when a
                    // single-line text field or the dialog container itself is
                    // focused — never override a focused base/agent button.
                    let input_focused = name.read(cx).focus_handle(cx).is_focused(window)
                        || branch.read(cx).focus_handle(cx).is_focused(window)
                        || contestants.iter().any(|row| {
                            row.model.read(cx).focus_handle(cx).is_focused(window)
                                || row.effort.read(cx).focus_handle(cx).is_focused(window)
                        });
                    if input_focused || focus.is_focused(window) {
                        self.submit_dialog(window, cx);
                        return true;
                    }
                    return false;
                }
                if let Some(DialogState {
                    focus,
                    dialog:
                        Dialog::Clone { url: first, to, .. }
                        | Dialog::CreateRepo { name: first, to, .. },
                    ..
                }) = &self.dialog
                {
                    // Return on Browse…, Public or a checkbox is for that.
                    let typing = [first, &to.path]
                        .iter()
                        .any(|input| input.read(cx).focus_handle(cx).is_focused(window));
                    if !typing && !focus.is_focused(window) {
                        return false;
                    }
                }
                self.submit_dialog(window, cx);
                true
            }
            _ => false,
        }
    }

    fn dialog_textarea_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        let Some(state) = &self.dialog else {
            return false;
        };
        match &state.dialog {
            Dialog::RepoSettings {
                prepare,
                archive,
                tracker,
                tracker_inputs,
                script_editor,
                ..
            } => {
                prepare.read(cx).focus_handle(cx).is_focused(window)
                    || archive.read(cx).focus_handle(cx).is_focused(window)
                    || tracker_inputs[*tracker]
                        .extra_prompt
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                    || script_editor.as_ref().is_some_and(|editor| {
                        editor.command.read(cx).focus_handle(cx).is_focused(window)
                    })
            }
            Dialog::OpenPr { body, .. } => body.read(cx).focus_handle(cx).is_focused(window),
            Dialog::FanOut { prompt, .. } => prompt.read(cx).focus_handle(cx).is_focused(window),
            Dialog::New { from, .. } => {
                from.cloud_prompt.read(cx).focus_handle(cx).is_focused(window)
            }
            _ => false,
        }
    }

    pub(super) fn open_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(about) = &self.about {
            about.close_focus.focus(window, cx);
            cx.notify();
            return;
        }
        let previous_focus = window.focused(cx);
        let focus = cx.focus_handle();
        let url_focus = cx.focus_handle().tab_stop(true).tab_index(1);
        let close_focus = cx.focus_handle().tab_stop(true).tab_index(2);
        close_focus.focus(window, cx);
        self.clear_sidebar_menus();
        self.file_menu = None;
        self.about = Some(AboutModal { previous_focus, focus, url_focus, close_focus });
        cx.notify();
    }

    pub(super) fn close_about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(about) = self.about.take() else {
            return;
        };
        if let Some(previous) = about.previous_focus {
            previous.focus(window, cx);
        } else {
            self.focus_current_tab(window, cx);
        }
        cx.notify();
    }

    pub(super) fn cycle_about_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(about) = &self.about else {
            return;
        };
        let next = if about.url_focus.is_focused(window) {
            about.close_focus.clone()
        } else {
            about.url_focus.clone()
        };
        next.focus(window, cx);
        cx.notify();
    }

    pub(super) fn open_new_worktree(
        &mut self,
        repo_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (repo, default_kind, manager) = {
            let core = self.core.read(cx);
            let Some(repo) = core.repos.iter().find(|repo| repo.id == repo_id).cloned() else {
                return;
            };
            (repo, core.config.default_pane_kind, core.manager.clone())
        };
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("my-feature"));
        let branch = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Existing branch, or blank for a new one")
        });
        let source_ref = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Issue #42, owner/repo#42, or GitHub URL")
        });
        let start_agent = default_kind.is_some_and(|kind| kind.is_agent());
        let agent_kind = default_kind
            .filter(|kind| kind.is_agent())
            .unwrap_or(tempest_core::types::PaneTabKind::Claude);
        let from = NewWorktreeFrom {
            mode: NewWorktreeMode::Blank,
            source_ref,
            issues: IssuePickerState::Idle,
            tracker_issues: Default::default(),
            start_agent,
            agent_kind,
            place: self.initial_place(&repo, cx),
            cloud_prompt: cx
                .new(|cx| TextareaState::new(window, cx).placeholder("What should Claude do?")),
            cloud_environments: Default::default(),
        };
        let dialog =
            Dialog::New { repo, name, branch, branches: Vec::new(), show_remote: false, from };
        self.open_dialog(dialog, window, cx);
        self.measure_place(cx);

        // Fill in the branch list when the VCS answers.
        let Some(manager) = manager else {
            return;
        };
        let repo_id = repo_id.to_owned();
        cx.spawn(async move |this, cx| {
            let listed = {
                let repo_id = repo_id.clone();
                cx.background_executor()
                    .spawn(async move { manager.lock().branch_options(&repo_id) })
                    .await
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState { dialog: Dialog::New { repo, branches, .. }, .. }) =
                    &mut this.dialog
                    && repo.id == repo_id
                {
                    *branches = listed;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Ask what the worktree should be called in the sidebar.
    pub(super) fn open_title_worktree(
        &mut self,
        worktree: Worktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = worktree.title.clone().unwrap_or_default();
        let placeholder = worktree.name.clone();
        let title = cx
            .new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(current));
        self.open_dialog(Dialog::Title { worktree, title }, window, cx);
    }

    pub(super) fn open_title_host_folder(
        &mut self,
        folder: tempest_core::hosts::HostFolder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = folder.worktree_path();
        let stand_in = Worktree {
            id: path.clone(),
            name: folder.name,
            path,
            repo_path: folder.repo.unwrap_or_default(),
            title: folder.title,
        };
        self.open_title_worktree(stand_in, window, cx);
    }

    pub(super) fn open_rename_worktree(
        &mut self,
        worktree: Worktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = worktree.name.clone();
        let name = cx.new(|cx| InputState::new(window, cx).default_value(current));
        self.open_dialog(Dialog::Rename { worktree, name }, window, cx);
    }

    pub(super) fn open_archive_worktree(
        &mut self,
        worktree: Worktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ask_to_archive(
            worktree,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            window,
            cx,
        );
    }

    /// Archive under the name the Worktree Manager gives it: the same
    /// script, branch choice and removal from Tempest.
    pub(super) fn open_delete_worktree(
        &mut self,
        worktree: Worktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ask_to_archive(
            worktree,
            true,
            false,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
            window,
            cx,
        );
    }

    /// Offer to delete a sibling contestant worktree from "Keep this one",
    /// carrying the warning about what is lost with it, whether that tells of
    /// uncommitted changes and of commits in a submodule (`None` if it says that
    /// it could not be told), the recorded worktree identity, keep context, and the
    /// remaining confirmation queue.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_delete_worktree_for_keep(
        &mut self,
        worktree: Worktree,
        dirty_warning: Option<String>,
        uncommitted: Option<bool>,
        submodules: Option<bool>,
        expected_identity: WorktreeIdentity,
        keep_context: KeepContext,
        keep_queue: Vec<KeepDeleteCandidate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ask_to_archive(
            worktree,
            true,
            true,
            Some(expected_identity),
            Some(keep_context),
            dirty_warning,
            uncommitted,
            submodules,
            keep_queue,
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn ask_to_archive(
        &mut self,
        worktree: Worktree,
        deleting: bool,
        from_keep: bool,
        expected_identity: Option<WorktreeIdentity>,
        keep_context: Option<KeepContext>,
        dirty_warning: Option<String>,
        uncommitted: Option<bool>,
        submodules: Option<bool>,
        keep_queue: Vec<KeepDeleteCandidate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Removing a directory removes every worktree inside it, with its
        // uncommitted work, and leaves its terminals in a folder that is gone.
        let (nested, vcs, manager) = {
            let core = self.core.read(cx);
            let nested: Vec<String> = core
                .worktrees
                .values()
                .flatten()
                .filter(|other| holds(&worktree.path, &other.path))
                .map(|other| other.name.clone())
                .collect();
            let vcs = core
                .repos
                .iter()
                .find(|repo| repo.path == worktree.repo_path)
                .map(|repo| repo.vcs_type)
                .unwrap_or(VcsType::Git);
            (nested, vcs, core.manager.clone())
        };
        if !nested.is_empty() {
            let verb = if deleting { "delete" } else { "archive" };
            self.notice.set(format!(
                "Cannot {verb} {} while it holds other worktrees ({}). Delete those first.",
                worktree.name,
                nested.join(", ")
            ));
            cx.notify();
            return;
        }
        let worktree_path = worktree.path.clone();
        let Some(manager) = manager else {
            self.open_dialog(
                Dialog::Archive {
                    worktree,
                    vcs,
                    branch: ArchiveBranchState::Ready(None),
                    delete_branch: true,
                    uncommitted,
                    submodules,
                    deleting,
                    from_keep,
                    expected_identity,
                    keep_context,
                    dirty_warning,
                    dirty_confirmed: false,
                    script: ArchiveScript::Run,
                    keep_queue,
                },
                window,
                cx,
            );
            return;
        };
        self.open_dialog(
            Dialog::Archive {
                worktree,
                vcs,
                branch: ArchiveBranchState::Pending,
                delete_branch: true,
                uncommitted,
                submodules,
                deleting,
                from_keep,
                expected_identity,
                keep_context,
                dirty_warning,
                dirty_confirmed: false,
                script: ArchiveScript::Run,
                keep_queue,
            },
            window,
            cx,
        );
        let dialog_id = self.dialog.as_ref().expect("archive dialog was just opened").id;

        cx.spawn(async move |this, cx| {
            let (deletable, changed, commits) = cx
                .background_executor()
                .spawn(async move {
                    let (deletable, target) = {
                        let manager = manager.lock();
                        let target = manager.sidebar_target(&worktree_path).filter(|_| !from_keep);
                        (manager.deletable_branch(&worktree_path), target)
                    };
                    let outer = target.as_ref().and_then(|it| it.has_uncommitted_changes().ok());
                    let work = target.and_then(|it| it.submodule_work().ok());
                    let changed = SubmoduleWork::uncommitted_with(work, outer);
                    let commits = work.map(|it| it.commits);
                    (deletable, changed, commits)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState {
                    id,
                    dialog: Dialog::Archive { branch, uncommitted, submodules, .. },
                    ..
                }) = &mut this.dialog
                    && *id == dialog_id
                {
                    *branch = ArchiveBranchState::Ready(deletable);
                    if !from_keep {
                        (*uncommitted, *submodules) = (changed, commits);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn set_new_worktree_mode(
        &mut self,
        mode: NewWorktreeMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = &mut self.dialog else {
            return;
        };
        if state.busy {
            return;
        }
        let dialog_id = state.id;
        let Dialog::New { repo, name, from, .. } = &mut state.dialog else {
            return;
        };
        from.mode = mode;
        state.error = None;
        if mode == NewWorktreeMode::Cloud {
            let prompt = from.cloud_prompt.clone();
            prompt.update(cx, |prompt, cx| prompt.focus(window, cx));
            self.load_cloud_branches(cx);
            self.load_cloud_environments(cx);
            return cx.notify();
        }
        let repo_path = repo.path.clone();
        let focus_target = match mode {
            NewWorktreeMode::Blank | NewWorktreeMode::Cloud => name.clone(),
            NewWorktreeMode::Issue | NewWorktreeMode::Tracker(_) | NewWorktreeMode::Pr => {
                from.source_ref.clone()
            }
        };
        let placeholder = match mode {
            NewWorktreeMode::Issue => "Issue #42, owner/repo#42, or GitHub URL",
            NewWorktreeMode::Tracker(IssueTracker::Linear) => "Linear issue TEM-9, or its URL",
            NewWorktreeMode::Tracker(IssueTracker::Ptrack) => "ptrack issue TEM-9, or its URL",
            NewWorktreeMode::Pr => "PR #142, owner/repo#142, or GitHub URL",
            NewWorktreeMode::Blank | NewWorktreeMode::Cloud => "",
        };
        if mode != NewWorktreeMode::Blank {
            from.source_ref.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx);
            });
        }
        let should_fetch_issues =
            from.picker_mut(mode).is_some_and(|picker| matches!(picker, IssuePickerState::Idle));
        if should_fetch_issues && let Some(picker) = from.picker_mut(mode) {
            *picker = IssuePickerState::Loading;
        }
        focus_target.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();

        if should_fetch_issues && let Some(provider) = self.core.read(cx).issue_provider(mode) {
            cx.spawn(async move |this, cx| {
                let fetched = cx
                    .background_executor()
                    .spawn(
                        async move { provider.list_open_issues(std::path::Path::new(&repo_path)) },
                    )
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(DialogState { id, dialog: Dialog::New { from, .. }, .. }) =
                        &mut this.dialog
                        && *id == dialog_id
                        && let Some(picker) = from.picker_mut(mode)
                    {
                        *picker = match fetched {
                            Ok(list) => IssuePickerState::Ready(list),
                            Err(error) => IssuePickerState::Error(error),
                        };
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    pub(super) fn fail_dialog(&mut self, error: impl Into<String>, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.dialog {
            state.error = Some(error.into());
        }
        self.stop_dialog_work(cx);
    }

    /// Give the open dialog back to the user, to be submitted again.
    pub(super) fn stop_dialog_work(&mut self, cx: &mut Context<Self>) {
        self.forget_dialog_placement(cx);
        if let Some(state) = &mut self.dialog {
            state.busy = false;
        }
        cx.notify();
    }

    pub(super) fn submit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Where a new worktree goes is decided first, off this thread; this
        // is called again when it has been.
        if self.decide_place(window, cx) {
            return;
        }
        // A worktree that is to be made on another machine.
        if self.dialog.as_ref().is_some_and(|state| !state.busy)
            && let Some(request) = self.host_worktree_request(cx)
        {
            return match request {
                Ok(request) => self.start_host_worktree(request, window, cx),
                Err(error) => self.fail_dialog(error, cx),
            };
        }
        if matches!(
            &self.dialog,
            Some(DialogState { busy: false, dialog: Dialog::MoveToHost(_), .. })
        ) {
            return self.submit_move_to_host(window, cx);
        }
        if matches!(
            &self.dialog,
            Some(DialogState { busy: false, dialog: Dialog::ConfirmContinueWithoutOmlx(_), .. })
        ) {
            return self.confirm_continue_without_omlx(window, cx);
        }
        match &self.dialog {
            Some(DialogState { busy: false, dialog: Dialog::New { from, .. }, .. })
                if from.mode == NewWorktreeMode::Cloud =>
            {
                return self.start_cloud_worktree(window, cx);
            }
            Some(DialogState { dialog: Dialog::Title { worktree, title }, .. })
                if tempest_core::cloud_worktrees::is_cloud_path(&worktree.path) =>
            {
                let (path, title) = (worktree.path.clone(), title.read(cx).value().to_string());
                self.core.update(cx, |core, cx| core.set_cloud_title(&path, &title, cx));
                return self.close_dialog(window, cx);
            }
            Some(DialogState { dialog: Dialog::Title { worktree, title }, .. })
                if tempest_core::hosts::is_host_path(&worktree.path) =>
            {
                let (path, title) = (worktree.path.clone(), title.read(cx).value().to_string());
                self.core.update(cx, |core, cx| core.set_host_title(&path, &title, cx));
                return self.close_dialog(window, cx);
            }
            Some(DialogState { busy: false, dialog: Dialog::ArchiveHost { .. }, .. }) => {
                return self.submit_archive_host_worktree(window, cx);
            }
            Some(DialogState { busy: true, dialog: Dialog::ArchiveHost { .. }, .. }) => {
                return;
            }
            Some(DialogState {
                busy: false,
                dialog: Dialog::LinearAutoNotConfigured { repo },
                ..
            }) => {
                let repo = repo.clone();
                self.open_repo_settings_tracker(repo, window, cx);
                return;
            }
            _ => {}
        }
        let Some(manager) = self.core.read(cx).manager.clone() else {
            return;
        };
        let reservation = self.dialog_reservation();
        let paths = self.core.read(cx).paths.clone();
        let Some(state) = &mut self.dialog else {
            return;
        };
        if state.busy {
            return;
        }
        match &state.dialog {
            Dialog::New { repo, name, branch, branches, from, .. } => match from.mode {
                NewWorktreeMode::Blank => {
                    let name = name.read(cx).value().trim().to_owned();
                    let branch = branch.read(cx).value().trim().to_owned();
                    if invalid_name(&name) {
                        return self.fail_dialog("Name contains invalid characters", cx);
                    }
                    let use_existing = branches.iter().any(|option| option.name == branch);
                    let repo_id = repo.id.clone();
                    state.busy = true;
                    state.error = None;
                    cx.spawn_in(window, async move |this, cx| {
                        let created = {
                            let repo_id = repo_id.clone();
                            cx.background_executor()
                                .spawn(async move {
                                    // Let go if it fails: the dialog, which lets go
                                    // of it too, can be closed by then.
                                    let room = HeldRoom::new(&paths, reservation);
                                    let mut manager = manager.lock();
                                    let branch = (!branch.is_empty()).then_some(branch.as_str());
                                    let created = manager.create_worktree(
                                        &repo_id,
                                        &name,
                                        branch,
                                        use_existing,
                                    )?;
                                    room.attach(&created.worktree.path);
                                    Ok::<_, VcsError>((created, manager.worktrees(&repo_id)))
                                })
                                .await
                        };
                        let _ = this.update_in(cx, |this, window, cx| match created {
                            Ok((created, worktrees)) => {
                                this.core.update(cx, |core, cx| {
                                    core.worktrees.insert(repo_id, worktrees);
                                    core.refresh_sidebar_info(cx);
                                    if let Some(at) = created.pr_checkout_at {
                                        core.pr_checkouts.remove_as_of(&created.worktree.path, at);
                                    }
                                    cx.notify();
                                });
                                this.dialog = None;
                                this.select_worktree(&created.worktree.path, window, cx);
                                // The worktree exists even if its prepare script failed.
                                this.notice.set_opt(created.notice());
                            }
                            Err(error) => this.fail_dialog(error.0, cx),
                        });
                    })
                    .detach();
                }
                // Started above.
                NewWorktreeMode::Cloud => {}
                NewWorktreeMode::Pr => {
                    let typed = from.source_ref.read(cx).value().trim().to_owned();
                    if tempest_core::issue::detect_github_url_kind(&typed)
                        == Some(tempest_core::issue::DetectedUrlKind::Issue)
                    {
                        return self.fail_dialog(
                            "That looks like an issue URL — switch to From Issue.",
                            cx,
                        );
                    }
                    let Some((slug, number)) =
                        tempest_core::pr::review::parse_review_target(&typed)
                    else {
                        return self
                            .fail_dialog("Enter a PR number, owner/repo#n, or GitHub PR URL", cx);
                    };
                    let repo_id = repo.id.clone();
                    self.close_dialog(window, cx);
                    self.check_out_pr(repo_id, slug, number, window, cx);
                }
                mode @ (NewWorktreeMode::Issue | NewWorktreeMode::Tracker(_)) => {
                    let typed = from.source_ref.read(cx).value().trim().to_owned();
                    if tempest_core::issue::detect_github_url_kind(&typed)
                        == Some(tempest_core::issue::DetectedUrlKind::PullRequest)
                    {
                        return self.fail_dialog(
                            "That looks like a pull request URL — switch to From PR.",
                            cx,
                        );
                    }
                    let wanted = match mode {
                        NewWorktreeMode::Tracker(tracker) => Some(tracker),
                        _ => None,
                    };
                    // An ID alone is in the tracker of the tab it is typed in.
                    // This one has none, and which it is can take the Keychain.
                    if wanted.is_none()
                        && tempest_core::issue::linear::parse_identifier(&typed).is_some()
                    {
                        state.busy = true;
                        state.error = None;
                        let dialog_id = state.id;
                        let core = self.core.read(cx);
                        let trackers = core.trackers.clone();
                        let settings =
                            core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                        cx.spawn(async move |this, cx| {
                            let tracker = cx
                                .background_executor()
                                .spawn(
                                    async move { tempest_linear::tracker_of(&trackers, &settings) },
                                )
                                .await;
                            let _ = this.update(cx, |this, cx| {
                                if this.dialog.as_ref().is_none_or(|open| open.id != dialog_id) {
                                    return;
                                }
                                this.fail_dialog(in_another_tab(Some(tracker)), cx);
                                // Not what is there now, if that was changed.
                                if let Some(DialogState {
                                    dialog: Dialog::New { from, .. },
                                    error,
                                    ..
                                }) = &mut this.dialog
                                    && from.source_ref.read(cx).value().trim() != typed
                                {
                                    *error = None;
                                }
                            });
                        })
                        .detach();
                        return cx.notify();
                    }
                    let bare = || wanted.unwrap_or_default();
                    let Some(issue_ref) = tempest_core::issue::parse_any_issue_target(&typed, bare)
                    else {
                        let error = match wanted {
                            Some(tracker) => {
                                format!("Enter a {tracker} issue ID such as TEM-9, or its URL")
                            }
                            None => "Enter an issue number, owner/repo#n, or GitHub issue URL"
                                .to_owned(),
                        };
                        return self.fail_dialog(error, cx);
                    };
                    let found = issue_ref.source.tracker();
                    if found != wanted {
                        return self.fail_dialog(in_another_tab(found), cx);
                    }
                    let Some(provider) = self.core.read(cx).issue_provider(mode) else {
                        return;
                    };
                    let ticket_client =
                        wanted.map(|tracker| self.core.read(cx).trackers[tracker].client().clone());
                    let repo_id = repo.id.clone();
                    let repo_path = repo.path.clone();
                    let start_agent = from.start_agent;
                    let agent_kind = from.agent_kind;
                    let dialog_id = state.id;
                    state.busy = true;
                    state.error = None;
                    cx.spawn_in(window, async move |this, cx| {
                        let made = {
                            let repo_id = repo_id.clone();
                            cx.background_executor()
                                .spawn(async move {
                                    let detail = provider.fetch_issue(
                                        std::path::Path::new(&repo_path),
                                        &issue_ref,
                                    )?;
                                    let images = ticket_client
                                        .as_ref()
                                        .filter(|_| start_agent)
                                        .map(|client| client.download_images(&detail))
                                        .unwrap_or_default();
                                    let (mut created, settings) = {
                                        let mut manager = manager.lock();
                                        let created = manager
                                            .create_worktree_from_issue(
                                                &repo_id, None, None, &detail,
                                            )
                                            .map_err(|error| error.0)?;
                                        (created, manager.repo_settings(&repo_path))
                                    };
                                    if let Some(client) = ticket_client
                                        && let Some(identifier) = detail.identifier.as_deref()
                                    {
                                        let tracker = client.tracker();
                                        let config = settings
                                            .tracker_config(tracker)
                                            .cloned()
                                            .unwrap_or_default();
                                        let target = config.effective_in_progress_status();
                                        if config.should_move_to_in_progress()
                                            && let Err(error) = client
                                                .on_server_of(&detail.url)
                                                .update_issue_state_by_name(identifier, target)
                                        {
                                            created.warnings.push(format!(
                                                "Could not move {tracker} issue {identifier} to \"{target}\": {error}"
                                            ));
                                        }
                                    }
                                    let worktrees = manager.lock().worktrees(&repo_id);
                                    let images = images.save(
                                        std::path::Path::new(&created.worktree.path),
                                        AgentKind::ALL
                                            .into_iter()
                                            .find(|kind| kind.to_pane_tab_kind() == agent_kind)
                                            .and_then(AgentKind::sees_attached_images_only),
                                    );
                                    created.warnings.extend(images.warning(
                                        detail.source.display_name(),
                                        &detail.label(),
                                    ));
                                    let initial_prompt = start_agent.then(|| {
                                        tempest_core::issue::issue_agent_prompt(&detail, &images)
                                    });
                                    Ok::<_, String>((created, worktrees, detail, initial_prompt))
                                })
                                .await
                        };
                        let _ = this.update_in(cx, |this, window, cx| match made {
                            Ok((created, worktrees, detail, initial_prompt)) => {
                                this.core.update(cx, |core, cx| {
                                    core.worktrees.insert(repo_id, worktrees);
                                    core.refresh_sidebar_info(cx);
                                    if let Some(at) = created.linked_at {
                                        core.issue_links.insert_as_of(
                                            created.worktree.path.clone(),
                                            detail.to_linked(),
                                            at,
                                        );
                                    }
                                    if let Some(at) = created.pr_checkout_at {
                                        core.pr_checkouts.remove_as_of(&created.worktree.path, at);
                                    }
                                    if start_agent {
                                        let tab = tempest_core::pane::default_worktree_tab(Some(
                                            agent_kind,
                                        ));
                                        if let (Some(terminal_id), Some(prompt)) =
                                            (&tab.terminal_id, initial_prompt)
                                        {
                                            core.first_prompts.insert(
                                                (
                                                    created.worktree.path.clone(),
                                                    terminal_id.clone(),
                                                ),
                                                prompt,
                                            );
                                        }
                                        core.trees.insert(
                                            created.worktree.path.clone(),
                                            tempest_core::pane::PaneNode::Leaf(
                                                tempest_core::pane::Pane::new(Some(tab)),
                                            ),
                                        );
                                        core.save_tree(&created.worktree.path, cx);
                                    } else if core
                                        .config
                                        .default_pane_kind
                                        .is_some_and(tempest_core::types::PaneTabKind::is_agent)
                                    {
                                        // The user unchecked "Start agent" — seed a shell
                                        // tab so selecting the new worktree does not
                                        // auto-launch the default agent anyway.
                                        let tab = tempest_core::pane::default_worktree_tab(Some(
                                            tempest_core::types::PaneTabKind::Shell,
                                        ));
                                        core.trees.insert(
                                            created.worktree.path.clone(),
                                            tempest_core::pane::PaneNode::Leaf(
                                                tempest_core::pane::Pane::new(Some(tab)),
                                            ),
                                        );
                                        core.save_tree(&created.worktree.path, cx);
                                    }
                                    cx.notify();
                                });
                                let same_dialog =
                                    this.dialog.as_ref().is_some_and(|s| s.id == dialog_id);
                                if same_dialog {
                                    this.dialog = None;
                                    this.select_worktree(&created.worktree.path, window, cx);
                                }
                                this.notice.set_opt(created.notice());
                                cx.notify();
                            }
                            Err(error) => {
                                if this.dialog.as_ref().is_some_and(|s| s.id == dialog_id) {
                                    this.fail_dialog(error, cx);
                                } else {
                                    this.notice.set(error);
                                    cx.notify();
                                }
                            }
                        });
                    })
                    .detach();
                }
            },
            Dialog::Title { worktree, title } => {
                let title = title.read(cx).value().trim().to_owned();
                // Left as it was: nothing to save, and saving would make an
                // agent's title the user's own, which agents may not change.
                if title == worktree.title.clone().unwrap_or_default() {
                    return self.close_dialog(window, cx);
                }
                let worktree_id = worktree.id.clone();
                let repo_path = worktree.repo_path.clone();
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let titled = cx
                        .background_executor()
                        .spawn(async move {
                            let mut manager = manager.lock();
                            // Nothing typed takes the title away.
                            manager.set_worktree_title(
                                &worktree_id,
                                Some(&title),
                                TitleSource::User,
                            )?;
                            let repo = manager
                                .repos()
                                .into_iter()
                                .find(|repo| repo.path == repo_path)
                                .ok_or_else(|| VcsError::new("Repository not found"))?;
                            let worktrees = manager.worktrees(&repo.id);
                            Ok::<_, VcsError>((repo.id, worktrees))
                        })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match titled {
                        Ok((repo_id, worktrees)) => {
                            this.core.update(cx, |core, cx| {
                                core.worktrees.insert(repo_id, worktrees);
                                cx.notify();
                            });
                            this.close_dialog(window, cx);
                        }
                        Err(error) => this.fail_dialog(error.0, cx),
                    });
                })
                .detach();
            }
            Dialog::Rename { worktree, name } => {
                let new_name = name.read(cx).value().trim().to_owned();
                let worktree_id = worktree.id.clone();
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let renamed = cx
                        .background_executor()
                        .spawn(async move {
                            let mut manager = manager.lock();
                            let renamed = manager.rename_worktree(&worktree_id, &new_name)?;
                            let worktrees = manager.worktrees(&renamed.repo_id);
                            Ok::<_, VcsError>((renamed, worktrees))
                        })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match renamed {
                        Ok((renamed, worktrees)) => {
                            this.core.update(cx, |core, cx| {
                                core.worktrees.insert(renamed.repo_id.clone(), worktrees);
                                let (old, new) = (&renamed.old_path, &renamed.new_path);
                                core.worktree_moved(old, new, cx);
                                if let Some(at) = renamed.link_moved_at {
                                    let issue = renamed.moved_issue_link;
                                    core.issue_links.move_as_of(old, new, issue, at);
                                }
                                if let Some(at) = renamed.pr_checkout_moved_at {
                                    let prev_at_old = core.pr_checkouts.get(old).cloned();
                                    let prev_at_new = core.pr_checkouts.get(new).cloned();
                                    let pr = renamed.moved_pr_checkout;
                                    core.pr_checkouts.move_as_of(old, new, pr, at);
                                    if let Some(moved) = core.pr_checkouts.get(new)
                                        && prev_at_new.as_ref() != Some(moved)
                                        && prev_at_old.as_ref() != Some(moved)
                                    {
                                        core.nudge_branch_pr_discovery();
                                    }
                                }
                            });
                            let mut notices = Vec::new();
                            if let Some(warning) = renamed.title_error {
                                notices.push(warning);
                            }
                            if let Some(warning) = renamed.issue_link_error {
                                notices.push(warning);
                            }
                            if !notices.is_empty() {
                                this.notice.set(notices.join("\n"));
                            }
                            this.close_dialog(window, cx);
                        }
                        Err(error) => this.fail_dialog(error.0, cx),
                    });
                })
                .detach();
            }
            Dialog::RepoSettings {
                repo,
                scripts,
                draft,
                prepare,
                archive,
                tracker,
                tracker_inputs,
                script_editor,
                ..
            } => {
                // Asked for by a script's Open File; resolved from the committed
                // settings snapshot after any open in-place edit is applied.
                let then_edit_script_id = state.then_edit_script_id.take();
                let dialog_id = state.id;
                let mut settings = (**draft).clone();
                settings.prepare_script = prepare.read(cx).value().to_string();
                settings.archive_script = archive.read(cx).value().to_string();
                if !*scripts {
                    settings.automatic_hosts =
                        settings.automatic_hosts.and_then(AutomaticHosts::normalized);
                    let chosen = *tracker;
                    for each in IssueTracker::ALL {
                        let config = settings.tracker_config_mut(each);
                        *config = tracker_inputs[each].read(config.take(), cx).normalized();
                    }
                    // One neither picked nor set up here is not chosen.
                    if draft.issue_tracker.is_some() || settings.tracker_config(chosen).is_some() {
                        settings.choose_tracker(chosen);
                    }
                    // Pickup is off in the other one now, so nothing hidden
                    // can be wrong.
                    if let Some(Err(error)) =
                        settings.tracker_config(chosen).map(LinearRepoConfig::validate)
                    {
                        return self.fail_dialog(error, cx);
                    }
                }
                // Commit an open in-place script form unless it is a completely
                // blank new-script form.
                if let Some(editor) = script_editor {
                    let values = read_script_editor(editor, cx);
                    let script_draft = values.as_draft();
                    if (editor.editing_id.is_some() || !draft_is_empty(&script_draft))
                        && let Err(error) = upsert_custom_script(
                            &mut settings.custom_scripts,
                            editor.editing_id.as_deref(),
                            &script_draft,
                            uuid::Uuid::new_v4().to_string(),
                            &tempest_core::config::home_dir(),
                        )
                    {
                        return self.fail_dialog(&error, cx);
                    }
                }
                let then_edit_path = then_edit_script_id.and_then(|script_id| {
                    settings
                        .custom_scripts
                        .as_ref()?
                        .iter()
                        .find(|script| script.id == script_id)?
                        .script_path
                        .clone()
                });
                let repo_path = repo.path.clone();
                let scripts = *scripts;
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let path = repo_path.clone();
                    // Manage Scripts and Repository Settings may be open in
                    // two windows at once: each writes only what it shows
                    // over the settings as they are now, so neither undoes
                    // the other's save.
                    let saved = cx
                        .background_executor()
                        .spawn(async move {
                            let mut manager = manager.lock();
                            let mut latest = manager.repo_settings(&repo_path);
                            if scripts {
                                latest.take_scripts_from(&settings);
                            } else {
                                latest.take_general_from(&settings);
                            }
                            manager.save_repo_settings(&repo_path, &latest).map(|()| latest)
                        })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match saved {
                        Ok(kept) => {
                            this.core.update(cx, |core, cx| {
                                core.repo_settings.insert(path.clone(), kept);
                                if !scripts {
                                    core.cancel_linear_pickup_for_repo(&path);
                                    core.trigger_linear_pickup_for_repo(&path, true, cx);
                                }
                                cx.notify();
                            });
                            // The toolbar's menu of scripts follows.
                            this.refresh_scripts(cx);
                            if this.dialog.as_ref().is_some_and(|state| state.id == dialog_id) {
                                this.close_dialog(window, cx);
                                if let Some(script_path) = then_edit_path {
                                    this.edit_script_file(&path, script_path, window, cx);
                                }
                            }
                        }
                        Err(error) => {
                            if this.dialog.as_ref().is_some_and(|state| state.id == dialog_id) {
                                this.fail_dialog(error.to_string(), cx);
                            } else {
                                this.notice.set(error.to_string());
                                cx.notify();
                            }
                        }
                    });
                })
                .detach();
            }
            Dialog::Clone { .. } | Dialog::CreateRepo { .. } => self.submit_clone(window, cx),
            Dialog::AddHost { target, install, .. } => {
                let (target, install) = (target.read(cx).value().trim().to_owned(), *install);
                self.submit_add_host(target, install, window, cx);
            }
            Dialog::AddHostFolder { machine, path, .. } => {
                // A space at the end may be part of the folder's name.
                let path = path.read(cx).value().trim_start().to_owned();
                let machine = machine.clone();
                self.submit_add_host_folder(machine, path, window, cx);
            }
            Dialog::ArchiveHost { .. } => {}
            Dialog::ForwardHostPort { machine, worktree, port_input, open_in_browser } => {
                let raw = port_input.read(cx).value().trim().to_owned();
                let Some(remote_port) = tempest_core::port_forward::parse_port_input(&raw) else {
                    return self.fail_dialog(
                        "Enter a port number (1–65535) or a loopback address such as localhost:3000.",
                        cx,
                    );
                };
                let (machine, worktree, open_in_browser) =
                    (machine.clone(), worktree.clone(), *open_in_browser);
                if let Some(state) = &mut self.dialog {
                    state.busy = true;
                    state.error = None;
                }
                cx.notify();
                let rx = self.core.update(cx, |core, cx| {
                    core.ensure_port_forward(
                        &worktree,
                        remote_port,
                        tempest_core::port_forward::ForwardInitiator::User,
                        !open_in_browser,
                        None,
                        cx,
                    )
                });
                cx.spawn_in(window, async move |this, cx| {
                    let outcome = rx.await;
                    let _ = this.update_in(cx, |app, window, cx| match outcome {
                        Ok(Ok((fwd, reused))) => {
                            app.close_dialog(window, cx);
                            let local_url = fwd.local_url();
                            let note = tempest_core::port_forward::describe_forward_action(
                                &machine,
                                fwd.remote_port,
                                fwd.local_port,
                                &local_url,
                                reused,
                            );
                            app.core.update(cx, |core, cx| {
                                core.notice.set(note);
                                cx.notify();
                            });
                            if open_in_browser {
                                app.open_forwarded_in_browser(&fwd.id, window, cx);
                            }
                        }
                        Ok(Err(err)) => {
                            app.fail_dialog(err.to_string(), cx);
                        }
                        Err(_) => {
                            app.fail_dialog("Port forward was cancelled.", cx);
                        }
                    });
                })
                .detach();
            }
            // Taken above: it is always made on its host.
            Dialog::NewHostWorktree { .. }
            | Dialog::MoveToHost(_)
            | Dialog::ConfirmContinueWithoutOmlx(_) => {}
            Dialog::LinkPr { worktree, url } => {
                let url = url.read(cx).value().trim().to_owned();
                // An address, or `owner/repo#12`; kept as the address.
                let Some((owner, repo, number)) =
                    tempest_core::pr::review::parse_pr_reference(&url)
                else {
                    return self.fail_dialog("That is not a pull request's address", cx);
                };
                let url = format!("https://github.com/{owner}/{repo}/pull/{number}");
                let worktree = worktree.clone();
                self.close_dialog(window, cx);
                self.link_pr(&worktree, url, window, cx);
            }
            Dialog::ReviewPr { repo_id, number } => {
                let text = number.read(cx).value().to_string();
                let Some((slug, number)) = tempest_core::pr::review::parse_review_target(&text)
                else {
                    return self.fail_dialog("Give a pull request's number, or its address", cx);
                };
                let repo_id = repo_id.clone();
                self.close_dialog(window, cx);
                self.check_out_pr(repo_id, slug, number, window, cx);
            }
            Dialog::Onboarding { root, programs } => {
                let root = root.read(cx).value().trim().to_owned();
                if programs.iter().any(|(_, found, optional)| !found && !optional) {
                    return self
                        .fail_dialog("Install the missing tools, then start Tempest again", cx);
                }
                if root.is_empty() {
                    return self.fail_dialog("Choose where worktrees are kept", cx);
                }
                let mut config = self.core.read(cx).config.clone();
                let baseline = self.core.read(cx).synced_change_review_backend.clone();
                config.worktree_root = root;
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let saving = config.clone();
                    let saved = cx
                        .background_executor()
                        .spawn(async move {
                            let mut guard = manager.lock();
                            guard.save_config_with_baseline(saving, &baseline)?;
                            Ok::<tempest_core::config::AppConfig, std::io::Error>(
                                guard.config().clone(),
                            )
                        })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| match saved {
                        Ok(merged) => {
                            this.core.update(cx, |core, cx| {
                                core.synced_change_review_backend =
                                    tempest_core::config::ChangeReviewBackendBaseline::from_config(
                                        &merged,
                                    );
                                core.config = merged;
                                cx.notify();
                            });
                            this.close_dialog(window, cx);
                        }
                        Err(error) => this.fail_dialog(error.to_string(), cx),
                    });
                })
                .detach();
            }
            Dialog::ScriptParameters { worktree, choice, values } => {
                let parameters = choice
                    .parameters
                    .iter()
                    .zip(values)
                    .map(|(parameter, value)| {
                        (parameter.name.clone(), value.read(cx).value().to_string())
                    })
                    .collect();
                let (worktree, choice) = (worktree.clone(), choice.clone());
                self.close_dialog(window, cx);
                self.start_script(worktree, choice, parameters, cx);
            }
            Dialog::NewEntry { dir, folder, name } => {
                let (dir_str, folder) = (dir.clone(), *folder);
                let name = name.read(cx).value().trim().to_owned();
                let dialog_id = state.id;
                let worktree = self.selected.clone();
                let host_target = tempest_core::hosts::parse_host_path(&dir_str).and_then(
                    |(machine, remote_dir)| {
                        let (root_machine, remote_root) =
                            worktree.as_deref().and_then(tempest_core::hosts::parse_host_path)?;
                        if root_machine != machine {
                            return None;
                        }
                        Some((machine.to_owned(), remote_root.to_owned(), remote_dir.to_owned()))
                    },
                );
                let is_host_dir = tempest_core::hosts::is_host_path(&dir_str);
                if is_host_dir && host_target.is_none() {
                    return self.fail_dialog("Directory does not belong to this host folder", cx);
                }
                let host = self.core.read(cx).host.clone();
                state.busy = true;
                state.error = None;
                cx.spawn_in(window, async move |this, cx| {
                    let is_host = host_target.is_some();
                    let dir_path = std::path::PathBuf::from(&dir_str);
                    let made: Result<String, tempest_core::file_tree::FsError> = cx
                        .background_executor()
                        .spawn(async move {
                            if let Some((machine, remote_root, remote_dir)) = host_target {
                                let Some(host) = host else {
                                    return Err(tempest_core::file_tree::FsError::Other(
                                        "herdr-core is not running".to_owned(),
                                    ));
                                };
                                let fs =
                                    crate::host_fs::HostFs::new(host.client().clone(), machine);
                                return if folder {
                                    fs.create_directory(&remote_root, &remote_dir, &name)
                                } else {
                                    fs.create_file(&remote_root, &remote_dir, &name)
                                };
                            }
                            let made = if folder {
                                tempest_core::file_tree::create_directory(&dir_path, &name)
                            } else {
                                tempest_core::file_tree::create_file(&dir_path, &name)
                            };
                            made.map(|path| path.to_string_lossy().into_owned())
                        })
                        .await;
                    let _ = this.update_in(cx, |this, window, cx| {
                        let same_dialog =
                            this.dialog.as_ref().is_some_and(|open| open.id == dialog_id);
                        match made {
                            Ok(path) => {
                                if same_dialog {
                                    this.close_dialog(window, cx);
                                }
                                if is_host && let Some(root) = worktree.as_deref() {
                                    this.refresh_directory(root, &dir_str, cx);
                                }
                                // Only open the new file if the user is still in
                                // the same worktree.
                                if !folder && this.selected == worktree {
                                    this.open_file(&path, None, None, window, cx);
                                }
                            }
                            Err(error) if same_dialog => this.fail_dialog(error.to_string(), cx),
                            Err(_) => {}
                        }
                    });
                })
                .detach();
            }
            Dialog::OpenPr { worktree, vcs, bookmark, title, body, draft, .. } => {
                let new = tempest_core::pr::NewPr {
                    title: title.read(cx).value().trim().to_owned(),
                    body: body.read(cx).value().to_string(),
                    draft: *draft,
                    bookmark_name: Some(bookmark.read(cx).value().trim().to_owned())
                        .filter(|name| *vcs == VcsType::Jj && !name.is_empty()),
                };
                if new.title.is_empty() {
                    return self.fail_dialog("A pull request needs a title", cx);
                }
                if *vcs == VcsType::Jj && new.bookmark_name.is_none() {
                    return self.fail_dialog("Name the bookmark to open it from", cx);
                }
                let (worktree, vcs) = (worktree.clone(), *vcs);
                state.busy = true;
                state.error = None;
                self.create_pr(worktree, vcs, new, window, cx);
            }
            Dialog::Archive {
                worktree,
                branch,
                delete_branch,
                uncommitted,
                submodules,
                deleting,
                from_keep,
                expected_identity,
                keep_context,
                dirty_warning,
                dirty_confirmed,
                script,
                ..
            } => {
                let ArchiveBranchState::Ready(branch) = branch else {
                    // Do not archive before the branch lookup completes, or
                    // branch deletion would be silently skipped.
                    return;
                };
                if dirty_warning.is_some() && !*dirty_confirmed {
                    let doing = if *deleting { "deleting" } else { "archiving" };
                    return self.fail_dialog(
                        format!("Confirm discarding these changes before {doing} this worktree."),
                        cx,
                    );
                }
                let (from_keep, script, deleting) = (*from_keep, *script, *deleting);
                // Confirmed, or said by the dialog before it was submitted.
                let work = UnsavedWork::Discard {
                    changes: *uncommitted != Some(false),
                    submodules: *submodules != Some(false),
                };
                let expected_identity = expected_identity.clone();
                let keep_context = keep_context.clone();
                let worktree = worktree.clone();
                let expected_branch = (*delete_branch).then(|| branch.clone()).flatten();
                let dialog_id = state.id;
                if from_keep && (expected_identity.is_none() || keep_context.is_none()) {
                    return self.fail_dialog(
                        "Cannot delete this worktree from Keep: its creation identity was not recorded.",
                        cx,
                    );
                }
                {
                    let core = self.core.read(cx);
                    if from_keep && core.live && core.host.is_none() {
                        return self.fail_dialog(
                            "Cannot delete this worktree from Keep without a connected terminal session (herdr-core).",
                            cx,
                        );
                    }
                    if let Some(ctx) = &keep_context {
                        if self.keep_generation != ctx.generation
                            || core.keep_run_generation(&ctx.run_id) != ctx.run_generation
                        {
                            return self.fail_dialog(
                                "Stopped cleanup: this Keep operation is no longer current.",
                                cx,
                            );
                        }
                        if !ctx.winner_is_listed(core) {
                            return self.fail_dialog(
                                format!(
                                    "Stopped cleanup: kept worktree {} is missing or was replaced.",
                                    ctx.winner_name
                                ),
                                cx,
                            );
                        }
                    }
                    if from_keep && core.is_worktree_agent_busy(&worktree.path) {
                        return self.fail_dialog(
                            "Cannot delete this worktree while its agent is still running or busy.",
                            cx,
                        );
                    }
                    // Its editors go with its tabs, and cannot be given back.
                    if core.has_unsaved_editors_in_worktree(&worktree.path, cx) {
                        return self.fail_dialog(unsaved_editors_error(deleting), cx);
                    }
                }
                if let Some(state) = &mut self.dialog {
                    state.busy = true;
                    state.error = None;
                }
                self.archive_worktree_now_checked(
                    worktree,
                    expected_branch,
                    Some(dialog_id),
                    from_keep,
                    work,
                    script,
                    expected_identity,
                    keep_context,
                    window,
                    cx,
                );
            }
            Dialog::FanOut { .. } => {
                return self.submit_fan_out_dialog(window, cx);
            }
            Dialog::LinearAutoNotConfigured { .. } => {
                unreachable!("handled before manager lock in submit_dialog")
            }
        }
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn archive_worktree_now_checked(
        &mut self,
        worktree: Worktree,
        expected_branch: Option<BranchAt>,
        dialog_id: Option<u64>,
        from_keep: bool,
        work: UnsavedWork,
        script: ArchiveScript,
        expected_identity: Option<WorktreeIdentity>,
        keep_context: Option<KeepContext>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dialog = dialog_id.map(|id| (cx.entity().downgrade(), id));
        self.core.update(cx, |core, cx| {
            core.archive_worktree_now_checked(
                worktree,
                expected_branch,
                dialog,
                from_keep,
                work,
                script,
                expected_identity,
                keep_context,
                cx,
            );
        });
    }

    // --- Rendering ---

    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        primary: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .px_3()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .text_size(px(12.))
            .when(primary, |button| button.bg(theme::blue()).text_color(theme::crust()))
            .when(!primary, |button| button.bg(theme::surface1()))
            .hover(|style| style.opacity(0.85))
            .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
            .child(label)
            .into_any_element()
    }

    /// The About Tempest modal, deferred above every other overlay (palette,
    /// Find, context menus, Settings, and active form dialogs).
    pub(super) fn render_about(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let about = self.about.as_ref()?;
        let url_focused = about.url_focus.is_focused(window);
        let close_focused = about.close_focus.is_focused(window);
        let card = div()
            .debug_selector(|| "about-dialog".to_owned())
            .w(px(340.))
            .p_5()
            .flex()
            .flex_col()
            .items_center()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(img(crate::assets::app_icon()).size(px(64.)).rounded_lg())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Tempest"),
                    )
                    .child(
                        div()
                            .debug_selector(|| "about-version".to_owned())
                            .text_size(px(12.))
                            .text_color(theme::subtext())
                            .child(about_version()),
                    ),
            )
            .child(
                div()
                    .id("about-url")
                    .debug_selector(|| "about-url".to_owned())
                    .track_focus(&about.url_focus)
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(if url_focused {
                        theme::blue()
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(theme::link())
                    .underline()
                    .hover(|style| style.opacity(0.8))
                    .on_click(|_, _, cx| cx.open_url(ABOUT_URL))
                    .child(ABOUT_URL_DISPLAY),
            )
            .child(
                div().pt_1().child(
                    div()
                        .id("about-close")
                        .debug_selector(|| "about-close".to_owned())
                        .track_focus(&about.close_focus)
                        .px_3()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(if close_focused {
                            theme::blue()
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .cursor_pointer()
                        .text_size(px(12.))
                        .bg(theme::surface1())
                        .hover(|style| style.opacity(0.85))
                        .on_click(cx.listener(|this, _, window, cx| this.close_about(window, cx)))
                        .child("Close"),
                ),
            );
        let backdrop = div()
            .id("about-backdrop")
            .debug_selector(|| "about-backdrop".to_owned())
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(px(120.))
            .bg(gpui_kit::black().opacity(0.4))
            .occlude()
            .key_context(ABOUT_KEY_CONTEXT)
            .track_focus(&about.focus)
            .on_action(cx.listener(|this, _: &AboutFocusNext, window, cx| {
                this.cycle_about_focus(window, cx);
            }))
            .on_action(cx.listener(|this, _: &AboutFocusPrev, window, cx| {
                this.cycle_about_focus(window, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.close_about(window, cx)),
            )
            .child(card);
        Some(deferred(backdrop).with_priority(3).into_any_element())
    }

    pub(super) fn render_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = self.dialog.as_ref()?;
        let label =
            |text: &'static str| div().text_size(px(11.)).text_color(theme::subtext()).child(text);
        let field = |input: &Entity<InputState>| {
            div()
                .rounded_md()
                .border_1()
                .border_color(theme::surface1())
                .child(Input::new(input).appearance(false))
        };

        let (title, body, confirm): (SharedString, AnyElement, &'static str) = match &state.dialog {
            Dialog::New { repo, name, branch, branches, show_remote, from } => {
                let busy = state.busy;
                let mode_tab = |id: &'static str,
                                text: &'static str,
                                target: NewWorktreeMode,
                                cx: &mut Context<Self>| {
                    let btn = Button::new(id)
                        .debug_selector(move || id.to_owned())
                        .xsmall()
                        .disabled(busy)
                        .label(text)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.set_new_worktree_mode(target, window, cx);
                        }));
                    if from.mode == target { btn.primary() } else { btn.outline() }
                };
                let mode_bar = div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(mode_tab("new-worktree-mode-blank", "Blank", NewWorktreeMode::Blank, cx))
                    .child(mode_tab(
                        "new-worktree-mode-issue",
                        "From Issue",
                        NewWorktreeMode::Issue,
                        cx,
                    ))
                    .child(mode_tab(
                        "new-worktree-mode-linear",
                        "From Linear",
                        NewWorktreeMode::Tracker(IssueTracker::Linear),
                        cx,
                    ))
                    .child(mode_tab(
                        "new-worktree-mode-ptrack",
                        "From ptrack",
                        NewWorktreeMode::Tracker(IssueTracker::Ptrack),
                        cx,
                    ))
                    .child(mode_tab("new-worktree-mode-pr", "From PR", NewWorktreeMode::Pr, cx))
                    .child(mode_tab(
                        "new-worktree-mode-cloud",
                        "Claude Cloud",
                        NewWorktreeMode::Cloud,
                        cx,
                    ));

                let (content, confirm_label): (AnyElement, &'static str) = match from.mode {
                    NewWorktreeMode::Blank => {
                        let typed = branch.read(cx).value();
                        let typed = typed.trim();
                        let badge = match branches.iter().find(|option| option.name == typed) {
                            _ if typed.is_empty() => None,
                            Some(option) if option.local => Some(("existing", theme::green())),
                            Some(_) => Some(("remote", theme::green())),
                            None => Some(("new", theme::blue())),
                        };
                        let suggested = branches
                            .iter()
                            .filter(|option| *show_remote || option.local)
                            .map(|option| option.name.as_str());
                        let suggestions = branch_suggestions(suggested, typed, branch, cx);
                        let remote_toggle = branches.iter().any(|option| !option.local).then(|| {
                            Checkbox::new("new-worktree-show-remote")
                                .small()
                                .checked(*show_remote)
                                .label("Show remote branches")
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    if let Some(DialogState {
                                        dialog: Dialog::New { show_remote, .. },
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        *show_remote = *checked;
                                        cx.notify();
                                    }
                                }))
                        });
                        let branch_label = match repo.vcs_type {
                            VcsType::Git => "Branch",
                            VcsType::Jj => "Start from bookmark",
                        };
                        (
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(label("Name"))
                                .child(field(name))
                                .child(
                                    div().flex().items_center().gap_2().child(label(branch_label))
                                        .children(badge.map(|(text, color)| {
                                            div().text_size(px(10.)).text_color(color).child(text)
                                        })),
                                )
                                .child(field(branch))
                                .children(suggestions)
                                .children(remote_toggle)
                                .children(
                                    from.place
                                        .as_ref()
                                        .map(|place| self.render_place(place, busy, cx)),
                                )
                                .into_any_element(),
                            "Create",
                        )
                    }
                    NewWorktreeMode::Issue | NewWorktreeMode::Tracker(_) => {
                        let tracker = match from.mode {
                            NewWorktreeMode::Tracker(tracker) => Some(tracker),
                            _ => None,
                        };
                        let query = from.source_ref.read(cx).value().to_string();
                        let picker_state =
                            tracker.map_or(&from.issues, |tracker| &from.tracker_issues[tracker]);
                        let picker: AnyElement = match picker_state {
                            IssuePickerState::Idle | IssuePickerState::Loading => div()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child("Loading open issues…")
                                .into_any_element(),
                            IssuePickerState::Error(error) => div()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(error.clone())
                                .into_any_element(),
                            IssuePickerState::Ready(issues) => {
                                let matches = tempest_core::issue::filter_issues(issues, &query);
                                if issues.is_empty() {
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme::overlay())
                                        .child(match tracker {
                                            Some(tracker) => format!(
                                                "No open {tracker} issues assigned to or created by you."
                                            ),
                                            None => "No open issues assigned to or created by you."
                                                .to_owned(),
                                        })
                                        .into_any_element()
                                } else if matches.is_empty() {
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme::overlay())
                                        .child(if tracker.is_some() {
                                            "No matching open issues (you can still enter any ID or URL)."
                                        } else {
                                            "No matching open issues (you can still enter any number or URL)."
                                        })
                                        .into_any_element()
                                } else {
                                    let mut list = div()
                                        .id("new-worktree-issue-picker")
                                        .debug_selector(|| "new-worktree-issue-picker".to_owned())
                                        .max_h(px(140.))
                                        .overflow_y_scroll()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(theme::surface1())
                                        .bg(theme::mantle())
                                        .p_1()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5();
                                    for issue in matches.into_iter().take(20) {
                                        let label = issue.label();
                                        // `issue-picker-row-42`, `issue-picker-row-TEM-9`.
                                        let row_id = format!(
                                            "issue-picker-row-{}",
                                            issue.identifier.clone().unwrap_or_else(|| issue.number.to_string())
                                        );
                                        let value = issue.target();
                                        let is_selected =
                                            issue.is_target(&query, tracker.unwrap_or_default());
                                        let source_ref = from.source_ref.clone();
                                        list = list.child(
                                            div()
                                                .id(SharedString::from(row_id.clone()))
                                                .debug_selector(move || row_id.clone())
                                                .px_2()
                                                .py_1()
                                                .rounded_sm()
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .text_size(px(12.))
                                                .when(is_selected, |row| row.bg(theme::surface1()))
                                                .hover(|style| style.bg(theme::surface0()))
                                                .on_click(move |_, window, cx| {
                                                    source_ref.update(cx, |input, cx| {
                                                        input.set_value(value.clone(), window, cx);
                                                    });
                                                })
                                                .child(
                                                    div()
                                                        .flex_none()
                                                        .text_color(theme::blue())
                                                        .child(label),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .truncate()
                                                        .child(issue.title.clone()),
                                                ),
                                        );
                                    }
                                    list.into_any_element()
                                }
                            }
                        };

                        let agents = [
                            (tempest_core::types::PaneTabKind::Claude, "Claude"),
                            (tempest_core::types::PaneTabKind::Codex, "Codex"),
                            (tempest_core::types::PaneTabKind::Pi, "Pi"),
                            (tempest_core::types::PaneTabKind::Antigravity, "Antigravity"),
                            (tempest_core::types::PaneTabKind::Vibe, "Mistral Vibe"),
                        ];
                        let agent_row = from.start_agent.then(|| {
                            let mut row = div().flex().items_center().gap_1p5();
                            for (kind, text) in agents {
                                let id = format!("new-worktree-agent-{text}").to_lowercase();
                                let sel_id = id.clone();
                                let btn = Button::new(SharedString::from(id))
                                    .debug_selector(move || sel_id.clone())
                                    .xsmall()
                                    .disabled(busy)
                                    .label(text)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(DialogState {
                                            busy: false,
                                            dialog: Dialog::New { from, .. },
                                            ..
                                        }) = &mut this.dialog
                                        {
                                            from.agent_kind = kind;
                                            cx.notify();
                                        }
                                    }));
                                row = row.child(if from.agent_kind == kind {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                });
                            }
                            row
                        });

                        (
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(label(match tracker {
                                    Some(IssueTracker::Linear) => {
                                        "Linear issue (ID such as TEM-9, or URL)"
                                    }
                                    Some(IssueTracker::Ptrack) => {
                                        "ptrack issue (ID such as TEM-9, or URL)"
                                    }
                                    None => "GitHub issue (number, owner/repo#n, or URL)",
                                }))
                                .child(
                                    div()
                                        .debug_selector(|| "new-worktree-source-ref".to_owned())
                                        .child(field(&from.source_ref)),
                                )
                                .child(label("Your open issues"))
                                .child(picker)
                                .child(
                                    Checkbox::new("new-worktree-start-agent")
                                        .debug_selector(|| "new-worktree-start-agent".to_owned())
                                        .small()
                                        .checked(from.start_agent)
                                        .disabled(busy)
                                        .label("Start agent with issue prompt")
                                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                            if let Some(DialogState {
                                                busy: false,
                                                dialog: Dialog::New { from, .. },
                                                ..
                                            }) = &mut this.dialog
                                            {
                                                from.start_agent = *checked;
                                                cx.notify();
                                            }
                                        })),
                                )
                                .children(agent_row)
                                .into_any_element(),
                            "Create",
                        )
                    }
                    NewWorktreeMode::Cloud => {
                        let typed = branch.read(cx).value();
                        // The session clones from GitHub, where a branch
                        // only on this Mac is not.
                        let remote = from.cloud_environments.branches.iter().map(String::as_str);
                        let suggestions = branch_suggestions(remote, typed.trim(), branch, cx);
                        let environments = self.render_cloud_environments(from, busy, cx);
                        (
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(label("What to do"))
                                .child(self.render_cloud_prompt(from))
                                .child(label("Name (optional)"))
                                .child(field(name))
                                .child(label("Start from branch (blank for the default one)"))
                                .child(field(branch))
                                .children(suggestions)
                                .when_some(environments, |form, environments| {
                                    form.child(label("Environment")).child(environments)
                                })
                                .child(
                                    div().text_size(px(11.)).text_color(theme::overlay()).child(
                                        "Claude works on it in the cloud, from what is on GitHub: unpushed commits are not there.",
                                    ),
                                )
                                .into_any_element(),
                            "Start",
                        )
                    }
                    NewWorktreeMode::Pr => (
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(label("GitHub pull request (number, owner/repo#n, or URL)"))
                            .child(
                                div()
                                    .debug_selector(|| "new-worktree-source-ref".to_owned())
                                    .child(field(&from.source_ref)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::overlay())
                                    .child("Fetches the PR head into tempest/pr-<n> and checks it out into a new worktree."),
                            )
                            .into_any_element(),
                        "Check Out",
                    ),
                };
                let repo_id_fan_out = repo.id.clone();
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(mode_bar)
                    .child(content)
                    .child(
                        div().pt_1().flex().items_center().child(
                            Button::new("new-worktree-fan-out")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Columns2)
                                .label("Run with several agents instead…")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_fan_out_dialog(Some(&repo_id_fan_out), window, cx);
                                })),
                        ),
                    )
                    .into_any_element();
                (format!("New Worktree in {}", repo.name).into(), body, confirm_label)
            }
            Dialog::Title { worktree, title } => {
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Name in the sidebar"))
                    .child(field(title))
                    .child(div().text_size(px(11.)).text_color(theme::overlay()).child(
                        if tempest_core::cloud_worktrees::is_cloud_path(&worktree.path) {
                            format!(
                                "Only what it is called here changes. Leave it empty to go by its name on claude.ai ({}).",
                                worktree.name
                            )
                        } else if tempest_core::hosts::is_host_path(&worktree.path)
                            && worktree.repo_path.is_empty()
                        {
                            format!(
                                "Only what it is called here changes: the folder on the host ({}) \
                                 stays as it is. Leave it empty to go by that name.",
                                worktree.name
                            )
                        } else {
                            format!(
                                "Only what it is called here changes: its directory, branch and \
                                 worktree name ({}) stay as they are. Leave it empty to go by that name.",
                                worktree.name
                            )
                        },
                    ))
                    .into_any_element();
                (format!("Rename {}", worktree.label()).into(), body, "Rename")
            }
            Dialog::Rename { worktree, name } => {
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("New directory name"))
                    .child(field(name))
                    .into_any_element();
                (format!("Rename Directory of {}", worktree.label()).into(), body, "Rename")
            }
            Dialog::Archive {
                worktree,
                vcs,
                branch,
                delete_branch,
                uncommitted,
                submodules,
                deleting,
                from_keep,
                dirty_warning,
                dirty_confirmed,
                ..
            } => {
                let (verb, confirm, action) = match *deleting {
                    true => ("Delete", "Delete", "delete"),
                    false => ("Archive", "Archive", "archive"),
                };
                // What was found when it opened. What turned up since has to
                // be confirmed (`dirty_warning`).
                let looked = matches!(branch, ArchiveBranchState::Ready(_)) && !*from_keep;
                let looked = looked && dirty_warning.is_none();
                let commits = match submodules {
                    _ if !looked => None,
                    Some(false) => None,
                    Some(true) => Some(
                        "A submodule or other repository in it has commits or stashes that are on no remote branch, which will be deleted.",
                    ),
                    None => Some(
                        "Whether a submodule or other repository in it has commits or stashes that are on no remote branch could not be told. Any will be deleted.",
                    ),
                };
                let changes = match uncommitted {
                    _ if !looked => None,
                    Some(false) => None,
                    Some(true) => Some("It has uncommitted changes, which will be deleted."),
                    None => Some(
                        "Whether it has uncommitted changes could not be told. Any will be deleted.",
                    ),
                };
                let lost = [("archive-uncommitted", changes), ("archive-submodules", commits)];
                let lost = lost.into_iter().filter_map(|(name, lost)| {
                    let line = div().debug_selector(|| name.to_owned()).text_size(px(12.));
                    Some(line.text_color(theme::yellow()).child(lost?))
                });
                let branch_row = match branch {
                    ArchiveBranchState::Pending => Some(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child("Checking branch…")
                            .into_any_element(),
                    ),
                    ArchiveBranchState::Ready(Some(branch)) => {
                        let text = match vcs {
                            VcsType::Git => format!("Also delete the branch {}", branch.name),
                            VcsType::Jj => format!("Also forget the bookmark {}", branch.name),
                        };
                        Some(
                            Checkbox::new("archive-delete-branch")
                                .debug_selector(|| "archive-delete-branch".to_owned())
                                .small()
                                .checked(*delete_branch)
                                .disabled(state.busy)
                                .label(text)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    if let Some(DialogState {
                                        dialog: Dialog::Archive { delete_branch, .. },
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        *delete_branch = *checked;
                                        cx.notify();
                                    }
                                }))
                                .into_any_element(),
                        )
                    }
                    ArchiveBranchState::Ready(None) => None,
                };
                let dirty_block = dirty_warning.as_ref().map(|warning| {
                    div()
                        .p_2p5()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::yellow().opacity(0.6))
                        .bg(theme::yellow().opacity(0.12))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::yellow())
                                .child(warning.clone()),
                        )
                        .child(
                            Checkbox::new("archive-confirm-dirty")
                                .debug_selector(|| "archive-confirm-dirty".to_owned())
                                .small()
                                .checked(*dirty_confirmed)
                                .disabled(state.busy)
                                .label(format!("Discard these changes and {action} this worktree"))
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    if let Some(DialogState {
                                        dialog: Dialog::Archive { dirty_confirmed, .. },
                                        error,
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        *dirty_confirmed = *checked;
                                        if *dirty_confirmed {
                                            *error = None;
                                        }
                                        cx.notify();
                                    }
                                })),
                        )
                        .into_any_element()
                });
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(div().text_size(px(13.)).text_color(theme::subtext()).child(format!(
                        "This removes the worktree and its directory:\n{}",
                        worktree.path
                    )))
                    .children(lost)
                    .children(dirty_block)
                    .children(branch_row)
                    .into_any_element();
                (format!("{verb} {}?", worktree.label()).into(), body, confirm)
            }
            Dialog::ArchiveHost {
                folder,
                worktree_path,
                open_terminals,
                probe,
                delete_branch,
                ..
            } => {
                let path_display = match probe {
                    HostArchiveProbe::Ready { by_git, .. } => by_git.as_str(),
                    HostArchiveProbe::Pending => folder.path.as_str(),
                };
                let unsaved_editors =
                    self.core.read(cx).has_unsaved_editors_in_worktree(worktree_path, cx).then(
                        || {
                            "It has unsaved editor changes; save or close them before archiving."
                                .to_owned()
                        },
                    );
                let (changes, commits) = match probe {
                    HostArchiveProbe::Pending => (None, None),
                    HostArchiveProbe::Ready { dirty, work, .. } => {
                        let sub_dirty = work.map(|it| it.uncommitted);
                        let submodules = work.map(|it| it.commits);
                        let changes = match (dirty, sub_dirty) {
                            (Ok(0), Some(false)) => None,
                            (Ok(0), Some(true)) => Some(
                                "A submodule or other repository in it has uncommitted changes, which will be lost."
                                    .to_owned(),
                            ),
                            (Ok(count), Some(true)) => Some(format!(
                                "{count} {} uncommitted changes there, and a submodule or other repository in it has uncommitted changes, which will be lost.",
                                if *count == 1 { "file has" } else { "files have" }
                            )),
                            (Ok(count), Some(false)) if *count > 0 => Some(format!(
                                "{count} {} uncommitted changes there, which will be lost.",
                                if *count == 1 { "file has" } else { "files have" }
                            )),
                            (Ok(count), None) if *count > 0 => Some(format!(
                                "{count} {} uncommitted changes there, which will be lost. Whether a submodule or other repository in it has uncommitted changes could not be checked; any there are lost.",
                                if *count == 1 { "file has" } else { "files have" }
                            )),
                            _ => Some(
                                "Whether it has uncommitted changes could not be checked; any there are lost."
                                    .to_owned(),
                            ),
                        };
                        let commits = match submodules {
                            Some(false) => None,
                            Some(true) => Some(
                                "A submodule or other repository in it has commits or stashes that are on no remote branch, which will be lost."
                                    .to_owned(),
                            ),
                            None => Some(
                                "Whether a submodule or other repository in it has commits or stashes that are on no remote branch could not be checked; any there are lost."
                                    .to_owned(),
                            ),
                        };
                        (changes, commits)
                    }
                };
                let terminals = (*open_terminals > 0).then(|| {
                    format!(
                        "{open_terminals} of its terminals {} still open, and will be closed.",
                        if *open_terminals == 1 { "is" } else { "are" }
                    )
                });
                let warnings = [
                    ("archive-unsaved-editors", unsaved_editors),
                    ("archive-uncommitted", changes),
                    ("archive-submodules", commits),
                    ("archive-open-terminals", terminals),
                ]
                .into_iter()
                .filter_map(|(name, text)| {
                    let text = text?;
                    Some(
                        div()
                            .debug_selector(|| name.to_owned())
                            .text_size(px(12.))
                            .text_color(theme::yellow())
                            .child(text),
                    )
                });
                let branch_row = match probe {
                    HostArchiveProbe::Pending => Some(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child("Checking branch…")
                            .into_any_element(),
                    ),
                    HostArchiveProbe::Ready { branch: Some(branch), .. } => Some(
                        Checkbox::new("archive-delete-branch")
                            .debug_selector(|| "archive-delete-branch".to_owned())
                            .small()
                            .checked(*delete_branch)
                            .disabled(state.busy)
                            .label(format!("Also delete the branch {}", branch.name))
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Some(DialogState {
                                    dialog: Dialog::ArchiveHost { delete_branch, .. },
                                    ..
                                }) = &mut this.dialog
                                {
                                    *delete_branch = *checked;
                                    cx.notify();
                                }
                            }))
                            .into_any_element(),
                    ),
                    HostArchiveProbe::Ready { branch: None, .. } => None,
                };
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(div().text_size(px(13.)).text_color(theme::subtext()).child(format!(
                        "This removes the worktree and its directory on {}:\n{path_display}",
                        folder.machine
                    )))
                    .children(warnings)
                    .children(branch_row)
                    .into_any_element();
                (format!("Archive {}?", folder.label()).into(), body, "Archive")
            }
            Dialog::RepoSettings {
                repo,
                scripts,
                draft,
                prepare,
                archive,
                tracker,
                tracker_inputs,
                script_editor,
                scroll,
                declared,
            } => {
                let area = |input: &Entity<TextareaState>, height: f32| {
                    div()
                        .h(px(height))
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .overflow_hidden()
                        .child(Textarea::new(input).appearance(false).h(px(height)))
                };
                let busy = state.busy;
                let toggle = |id: &'static str,
                              text: &'static str,
                              on: bool,
                              cx: &mut Context<Self>,
                              change: fn(&mut RepoSettings, bool)| {
                    Checkbox::new(id).small().checked(on).disabled(busy).label(text).on_click(
                        cx.listener(move |this, checked: &bool, _, cx| {
                            if let Some(DialogState {
                                busy: false,
                                dialog: Dialog::RepoSettings { draft, .. },
                                ..
                            }) = &mut this.dialog
                            {
                                change(draft, *checked);
                                cx.notify();
                            }
                        }),
                    )
                };
                let shown = |hidden: Option<bool>| hidden != Some(true);
                let editing_id = script_editor.as_ref().and_then(|e| e.editing_id.clone());
                let mut body = div().flex().flex_col().gap_2();
                if !*scripts {
                    body = body
                        .child(label("Prepare worktree script"))
                        .child(area(prepare, 48.))
                        .child(label("Archive worktree script"))
                        .child(area(archive, 48.));
                }
                if *scripts {
                    body = body
                        .child(label("Scripts offered by Run Script (click one to hide it)"))
                        .child(toggle(
                            "repo-package-scripts",
                            "package.json scripts",
                            shown(draft.disable_package_scripts),
                            cx,
                            |settings, on| settings.disable_package_scripts = Some(!on),
                        ))
                        .children(declared_scripts("package.json", declared, draft, cx))
                        .child(toggle(
                            "repo-maven-scripts",
                            "Maven goals",
                            shown(draft.disable_maven_scripts),
                            cx,
                            |settings, on| settings.disable_maven_scripts = Some(!on),
                        ))
                        .children(declared_scripts("Maven", declared, draft, cx))
                        .child(toggle(
                            "repo-gradle-scripts",
                            "Gradle tasks",
                            shown(draft.disable_gradle_scripts),
                            cx,
                            |settings, on| settings.disable_gradle_scripts = Some(!on),
                        ))
                        .children(declared_scripts("Gradle", declared, draft, cx))
                        .child(toggle(
                            "repo-just-scripts",
                            "Justfile recipes",
                            shown(draft.disable_just_scripts),
                            cx,
                            |settings, on| settings.disable_just_scripts = Some(!on),
                        ))
                        .children(declared_scripts("Justfile", declared, draft, cx))
                        .child(label("Custom scripts"));

                    let custom_scripts: Vec<_> = draft.custom_scripts.iter().flatten().collect();
                    if custom_scripts.is_empty() && script_editor.is_none() {
                        body = body.child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::overlay())
                                .child("No custom scripts yet."),
                        );
                    }
                    for (index, script) in custom_scripts.into_iter().enumerate() {
                        let is_editing = editing_id.as_deref() == Some(script.id.as_str());
                        let preview = match &script.script_path {
                            Some(path) => path.clone(),
                            None => {
                                let mut lines = script.script.lines();
                                let first = lines.next().unwrap_or("");
                                if lines.next().is_some() {
                                    format!("{first} …")
                                } else {
                                    first.to_owned()
                                }
                            }
                        };
                        let param_summary =
                            script.parameters.as_ref().filter(|p| !p.is_empty()).map(
                                |parameters| {
                                    let names: Vec<&str> = parameters
                                        .iter()
                                        .map(|p| {
                                            if p.display_name.is_empty() {
                                                p.name.as_str()
                                            } else {
                                                p.display_name.as_str()
                                            }
                                        })
                                        .collect();
                                    format!("({})", names.join(", "))
                                },
                            );
                        let behavior_badge = match script.effective_output_behavior() {
                            ScriptOutputBehavior::KeepOpen => None,
                            other => Some(other.label()),
                        };
                        let delete_tip = format!("Delete \"{}\"", script.name);
                        body = body.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_2p5()
                                .py_1p5()
                                .rounded_md()
                                .bg(theme::mantle())
                                .border_1()
                                .border_color(if is_editing {
                                    theme::blue()
                                } else {
                                    theme::surface1()
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .text_size(px(12.))
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .truncate()
                                                        .child(script.name.clone()),
                                                )
                                                .children(behavior_badge.map(|badge| {
                                                    div()
                                                        .flex_none()
                                                        .px_1p5()
                                                        .py(px(1.))
                                                        .rounded_sm()
                                                        .bg(theme::surface0())
                                                        .text_size(px(10.))
                                                        .text_color(theme::subtext())
                                                        .child(badge)
                                                })),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .min_w_0()
                                                .text_size(px(11.))
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .font_family(tempest_ui::theme::mono_font())
                                                        .text_color(theme::overlay())
                                                        .child(preview),
                                                )
                                                .children(param_summary.map(|summary| {
                                                    div()
                                                        .min_w_0()
                                                        .max_w(px(180.))
                                                        .truncate()
                                                        .text_color(theme::blue())
                                                        .child(summary)
                                                })),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "repo-script-edit-{index}"
                                            )))
                                            .debug_selector(move || {
                                                format!("repo-script-edit-{index}")
                                            })
                                            .ghost()
                                            .xsmall()
                                            .disabled(busy)
                                            .label("Edit")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_edit_custom_script(index, window, cx);
                                            })),
                                        )
                                        // A script kept in a file can also be opened directly in an editor tab.
                                        .children(script.script_path.as_ref().map(|_| {
                                            let script_id = script.id.clone();
                                            Button::new(SharedString::from(format!(
                                                "repo-script-open-file-{index}"
                                            )))
                                            .debug_selector(move || {
                                                format!("repo-script-open-file-{index}")
                                            })
                                            .ghost()
                                            .xsmall()
                                            .disabled(busy)
                                            .icon(IconName::FileCode)
                                            .tooltip("Save, and open the file in the editor")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if let Some(state) =
                                                    this.dialog.as_mut().filter(|state| !state.busy)
                                                {
                                                    state.then_edit_script_id =
                                                        Some(script_id.clone());
                                                }
                                                this.submit_dialog(window, cx);
                                            }))
                                        }))
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "repo-script-remove-{index}"
                                            )))
                                            .debug_selector(move || {
                                                format!("repo-script-remove-{index}")
                                            })
                                            .ghost()
                                            .xsmall()
                                            .disabled(busy)
                                            .icon(IconName::Trash)
                                            .tooltip(delete_tip)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.remove_custom_script(index, window, cx);
                                            })),
                                        ),
                                ),
                        );
                    }

                    // In-place script editor (add or edit) or "+ Add Script" button.
                    if let Some(editor) = script_editor {
                        let cur_values = read_script_editor(editor, cx);
                        let from_file = cur_values.from_file;
                        let cur_behavior = cur_values.output_behavior;
                        let cur_draft = cur_values.as_draft();
                        let has_script = draft_has_script(&cur_draft);
                        let is_running = matches!(
                            editor.test_run,
                            Some(TestRunState::Starting { .. } | TestRunState::Running { .. })
                        );
                        let can_test = has_script && !is_running && !busy;
                        let behavior_button =
                            |id: &'static str,
                             behavior: ScriptOutputBehavior,
                             cx: &mut Context<Self>| {
                                let button = Button::new(id)
                                    .debug_selector(move || id.to_owned())
                                    .xsmall()
                                    .disabled(busy)
                                    .label(behavior.label())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_custom_script_output_behavior(behavior, cx);
                                    }));
                                if behavior == cur_behavior {
                                    button.primary()
                                } else {
                                    button.outline()
                                }
                            };
                        let mode_button =
                            |id: &'static str,
                             text: &'static str,
                             file: bool,
                             cx: &mut Context<Self>| {
                                let button = Button::new(id)
                                    .debug_selector(move || id.to_owned())
                                    .xsmall()
                                    .disabled(busy)
                                    .label(text)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_custom_script_mode(file, cx);
                                    }));
                                if file == from_file { button.primary() } else { button.outline() }
                            };
                        let script_input: AnyElement = if from_file {
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .font_family(tempest_ui::theme::mono_font())
                                        .child(field(&editor.file)),
                                )
                                .child(
                                    Button::new("repo-script-browse")
                                        .debug_selector(|| "repo-script-browse".to_owned())
                                        .outline()
                                        .small()
                                        .disabled(busy)
                                        .label("Browse…")
                                        .on_click(cx.listener({
                                            let script_file = editor.file.clone();
                                            move |this, _, window, cx| {
                                                this.browse_for_file(
                                                    script_file.clone(),
                                                    window,
                                                    cx,
                                                )
                                            }
                                        })),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .h(px(88.))
                                .rounded_md()
                                .border_1()
                                .border_color(theme::surface1())
                                .overflow_hidden()
                                .font_family(tempest_ui::theme::mono_font())
                                .child(Textarea::new(&editor.command).appearance(false).h(px(88.)))
                                .into_any_element()
                        };

                        let mut params_section = div().flex().flex_col().gap_1p5().child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(label("Parameters"))
                                .child(
                                    Button::new("repo-script-param-add")
                                        .debug_selector(|| "repo-script-param-add".to_owned())
                                        .ghost()
                                        .xsmall()
                                        .disabled(busy)
                                        .icon(IconName::Plus)
                                        .label("Add")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.add_custom_script_parameter(window, cx);
                                        })),
                                ),
                        );
                        if editor.parameters.is_empty() {
                            params_section =
                            params_section
                                .child(div().text_size(px(11.)).text_color(theme::overlay()).child(
                                "No parameters. Values will be available as environment variables.",
                            ));
                        }
                        for (param_index, row) in editor.parameters.iter().enumerate() {
                            params_section =
                                params_section.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(div().flex_1().child(field(&row.display_name)))
                                        .child(
                                            div()
                                                .flex_1()
                                                .font_family(tempest_ui::theme::mono_font())
                                                .child(field(&row.name)),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "repo-script-param-remove-{param_index}"
                                            )))
                                            .debug_selector(move || {
                                                format!("repo-script-param-remove-{param_index}")
                                            })
                                            .ghost()
                                            .xsmall()
                                            .disabled(busy)
                                            .icon(IconName::X)
                                            .tooltip("Remove parameter")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.remove_custom_script_parameter(
                                                    param_index,
                                                    cx,
                                                );
                                            })),
                                        ),
                                );
                        }

                        let test_status: Option<AnyElement> = match &editor.test_run {
                            Some(TestRunState::Starting { .. } | TestRunState::Running { .. }) => {
                                Some(
                                    Button::new("repo-script-test-stop")
                                        .debug_selector(|| "repo-script-test-stop".to_owned())
                                        .outline()
                                        .small()
                                        .icon(Icon::new(IconName::Square).text_color(theme::red()))
                                        .label("Stop")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.stop_test_run(cx);
                                        }))
                                        .into_any_element(),
                                )
                            }
                            Some(TestRunState::Stopped) => Some(
                                div()
                                    .debug_selector(|| "repo-script-test-status".to_owned())
                                    .text_size(px(11.))
                                    .text_color(theme::overlay())
                                    .child("Stopped")
                                    .into_any_element(),
                            ),
                            Some(TestRunState::Finished { exit_code: 0 }) => Some(
                                div()
                                    .debug_selector(|| "repo-script-test-status".to_owned())
                                    .text_size(px(11.))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme::green())
                                    .child("Success")
                                    .into_any_element(),
                            ),
                            Some(TestRunState::Finished { exit_code }) => Some(
                                div()
                                    .debug_selector(|| "repo-script-test-status".to_owned())
                                    .text_size(px(11.))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme::red())
                                    .child(format!("Failed (exit {exit_code})"))
                                    .into_any_element(),
                            ),
                            Some(TestRunState::Failed(message)) => Some(
                                div()
                                    .debug_selector(|| "repo-script-test-status".to_owned())
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(theme::red())
                                    .child(message.clone())
                                    .into_any_element(),
                            ),
                            None => None,
                        };

                        let save_label = if editor.editing_id.is_some() {
                            "Update Script"
                        } else {
                            "Add Script"
                        };
                        let editor_card = div()
                            .debug_selector(|| "repo-script-editor".to_owned())
                            .p_3()
                            .rounded_lg()
                            .bg(theme::mantle())
                            .border_1()
                            .border_color(theme::surface1())
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(if editor.editing_id.is_some() {
                                        "Edit Script"
                                    } else {
                                        "New Script"
                                    }),
                            )
                            .child(label("Script name"))
                            .child(field(&editor.name))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(mode_button(
                                        "repo-script-command",
                                        "Write Script",
                                        false,
                                        cx,
                                    ))
                                    .child(mode_button(
                                        "repo-script-file",
                                        "Link Script File",
                                        true,
                                        cx,
                                    )),
                            )
                            .child(script_input)
                            .child(params_section)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(label("Run pane"))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_1p5()
                                            .child(behavior_button(
                                                "repo-script-output-keep-open",
                                                ScriptOutputBehavior::KeepOpen,
                                                cx,
                                            ))
                                            .child(behavior_button(
                                                "repo-script-output-close-on-complete",
                                                ScriptOutputBehavior::CloseOnComplete,
                                                cx,
                                            ))
                                            .child(behavior_button(
                                                "repo-script-output-notify-only",
                                                ScriptOutputBehavior::NotifyOnly,
                                                cx,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(theme::overlay())
                                            .child(cur_behavior.description()),
                                    ),
                            )
                            .children(editor.error.clone().map(|error| {
                                div().text_size(px(11.)).text_color(theme::red()).child(error)
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .pt_1()
                                    .child(
                                        Button::new("repo-script-test-run")
                                            .debug_selector(|| "repo-script-test-run".to_owned())
                                            .outline()
                                            .small()
                                            .icon(
                                                Icon::new(IconName::Play)
                                                    .text_color(theme::green()),
                                            )
                                            .label(if is_running {
                                                "Running…"
                                            } else {
                                                "Test Run"
                                            })
                                            .disabled(!can_test)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.test_run_custom_script(cx);
                                            })),
                                    )
                                    .children(test_status)
                                    .child(div().flex_1())
                                    .child(
                                        Button::new("repo-script-cancel")
                                            .debug_selector(|| "repo-script-cancel".to_owned())
                                            .ghost()
                                            .small()
                                            .disabled(busy)
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                if let Some(DialogState {
                                                    focus,
                                                    busy: false,
                                                    dialog:
                                                        Dialog::RepoSettings { script_editor, .. },
                                                    ..
                                                }) = &mut this.dialog
                                                {
                                                    let focus = focus.clone();
                                                    *script_editor = None;
                                                    focus.focus(window, cx);
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("repo-script-save")
                                            .debug_selector(|| "repo-script-save".to_owned())
                                            .primary()
                                            .small()
                                            .disabled(busy)
                                            .label(save_label)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.commit_custom_script(window, cx);
                                            })),
                                    ),
                            );
                        body = body.child(editor_card);
                    } else {
                        body = body.child(
                            div().child(
                                Button::new("repo-script-add-new")
                                    .debug_selector(|| "repo-script-add-new".to_owned())
                                    .outline()
                                    .small()
                                    .disabled(busy)
                                    .icon(IconName::Plus)
                                    .label("Add Script")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_new_custom_script(window, cx);
                                    })),
                            ),
                        );
                    }
                }
                let global_include_off =
                    self.core.read(cx).config.worktree_include_disabled == Some(true);
                let tracker = *tracker;
                let tracker_section = (!*scripts).then(|| {
                    let config = draft.tracker_config(tracker).cloned().unwrap_or_default();
                    let inputs = &tracker_inputs[tracker];
                    let (teams_result, teams_loading, has_global_instructions) = {
                        let core = self.core.read(cx);
                        (
                            core.linear_auto.teams[tracker].clone(),
                            core.linear_auto.teams_loading[tracker],
                            core.config
                                .auto_pickup_instructions(tracker)
                                .and_then(tempest_core::issue::sanitize_instructions)
                                .is_some(),
                        )
                    };
                    let (teams, teams_error): (Vec<tempest_linear::TeamWithStates>, Option<String>) =
                        match &teams_result {
                            Some(Ok(teams)) => (teams.clone(), None),
                            Some(Err(err)) => (Vec::new(), Some(err.clone())),
                            None => (Vec::new(), None),
                        };
                    let selected_team = inputs.team_key.read(cx).value().trim().to_ascii_uppercase();
                    let state_names: Vec<String> = if let Some(team) =
                        teams.iter().find(|t| t.key.eq_ignore_ascii_case(&selected_team))
                    {
                        team.sorted_states().into_iter().map(|s| s.name.clone()).collect()
                    } else {
                        let mut seen = std::collections::HashSet::new();
                        let mut out = Vec::new();
                        for team in &teams {
                            for st in team.sorted_states() {
                                if seen.insert(st.name.to_ascii_lowercase()) {
                                    out.push(st.name.clone());
                                }
                            }
                        }
                        out
                    };

                    let state_chips = |prefix: &'static str,
                                       target: Entity<InputState>,
                                       current_val: String,
                                       names: &[String],
                                       cx: &mut Context<Self>| {
                        if names.is_empty() {
                            return None;
                        }
                        let mut row = div().flex().flex_wrap().gap_1();
                        for (idx, name) in names.iter().enumerate() {
                            let active = !current_val.is_empty()
                                && current_val.trim().eq_ignore_ascii_case(name);
                            let target = target.clone();
                            let value = name.clone();
                            row = row.child(
                                Button::new(SharedString::from(format!("{prefix}-{idx}")))
                                    .outline()
                                    .xsmall()
                                    .when(active, |btn| btn.primary())
                                    .disabled(busy)
                                    .label(name.clone())
                                    .on_click(cx.listener(move |_, _, window, cx| {
                                        target.update(cx, |input, cx| {
                                            input.set_value(value.clone(), window, cx);
                                        });
                                        cx.notify();
                                    })),
                            );
                        }
                        Some(row)
                    };

                    let mut team_chips = div().flex().flex_wrap().gap_1();
                    if !teams.is_empty() {
                        let target = inputs.team_key.clone();
                        team_chips = team_chips.child(
                            Button::new("repo-linear-team-any")
                                .outline()
                                .xsmall()
                                .when(selected_team.is_empty(), |btn| btn.primary())
                                .disabled(busy)
                                .label("Any team")
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    target.update(cx, |input, cx| {
                                        input.set_value(String::new(), window, cx);
                                    });
                                    cx.notify();
                                })),
                        );
                        for team in &teams {
                            let active = selected_team.eq_ignore_ascii_case(&team.key);
                            let target = inputs.team_key.clone();
                            let key = team.key.clone();
                            team_chips = team_chips.child(
                                Button::new(SharedString::from(format!(
                                    "repo-linear-team-{}",
                                    team.key
                                )))
                                .outline()
                                .xsmall()
                                .when(active, |btn| btn.primary())
                                .disabled(busy)
                                .label(format!("{} — {}", team.key, team.name))
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    target.update(cx, |input, cx| {
                                        input.set_value(key.clone(), window, cx);
                                    });
                                    cx.notify();
                                })),
                            );
                        }
                    }

                    let move_in_progress = config.should_move_to_in_progress();
                    let move_done = config.should_move_to_done();
                    let auto_pickup = config.is_auto_pickup_enabled();
                    let request_pr = config.should_request_pr();
                    let max_concurrent = config.effective_max_concurrent();
                    let scope = config.effective_scope();
                    let selected_agent = config.agent;
                    let avail_val = inputs.available_status.read(cx).value().to_string();
                    let in_prog_val = inputs.in_progress_status.read(cx).value().to_string();
                    let done_val = inputs.done_status.read(cx).value().to_string();

                    let mut tracker_row = div().flex().gap_1();
                    for choice in IssueTracker::ALL {
                        let id = format!("repo-tracker-{}", choice.key());
                        let selector = id.clone();
                        tracker_row = tracker_row.child(
                            Button::new(SharedString::from(id))
                                .debug_selector(move || selector.clone())
                                .outline()
                                .xsmall()
                                .when(choice == tracker, |btn| btn.primary())
                                .disabled(busy)
                                .label(choice.name())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.choose_repo_tracker(choice, cx);
                                })),
                        );
                    }

                    let mut section = div()
                        .mt_2()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme::surface1())
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child("Issue tracker"),
                        )
                        .child(tracker_row)
                        .child(
                            div().text_size(px(11.)).text_color(theme::overlay()).child(
                                "Automatic pickup takes this repository's tickets from here only, and an ID alone, such as TEM-9, means one here. Each tracker keeps its own settings below.",
                            ),
                        )
                        .child(label("Team key (optional, e.g. TEM)"))
                        .child(field(&inputs.team_key))
                        .when(!teams.is_empty(), |s| s.child(team_chips))
                        .when(teams_loading && teams.is_empty(), |s| {
                            s.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::overlay())
                                    .child(format!(
                                        "Loading teams and workflow statuses from {tracker}…"
                                    )),
                            )
                        })
                        .children(teams_error.map(|err| {
                            let not_connected = err.to_ascii_lowercase().contains("not connected");
                            let color = if not_connected { theme::overlay() } else { theme::red() };
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(px(11.))
                                        .text_color(color)
                                        .child(if not_connected {
                                            err
                                        } else {
                                            format!("Could not load {tracker} teams: {err}")
                                        }),
                                )
                                .when(!not_connected, |row| {
                                    row.child(
                                        Button::new("repo-linear-teams-retry")
                                            .outline()
                                            .xsmall()
                                            .disabled(busy || teams_loading)
                                            .label("Retry")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.core.update(cx, |core, cx| {
                                                    core.load_tracker_teams(tracker, cx);
                                                });
                                            })),
                                    )
                                })
                        }))
                        .child(
                            Checkbox::new("repo-linear-move-in-progress")
                                .debug_selector(|| "repo-linear-move-in-progress".to_owned())
                                .small()
                                .checked(move_in_progress)
                                .disabled(busy)
                                .label("Move ticket to In Progress status when a worktree is created")
                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    if let Some(DialogState {
                                        busy: false,
                                        dialog: Dialog::RepoSettings { draft, .. },
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        draft
                                            .edit_tracker_config(tracker)
                                            .move_to_in_progress = Some(*checked);
                                        cx.notify();
                                    }
                                })),
                        )
                        .when(move_in_progress, |s| {
                            let chips = state_chips(
                                "repo-linear-in-progress-chip",
                                inputs.in_progress_status.clone(),
                                in_prog_val,
                                &state_names,
                                cx,
                            );
                            s.child(
                                div()
                                    .pl_5()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(label("In Progress status"))
                                    .child(field(&inputs.in_progress_status))
                                    .children(chips),
                            )
                        })
                        .child(
                            Checkbox::new("repo-linear-move-done")
                                .debug_selector(|| "repo-linear-move-done".to_owned())
                                .small()
                                .checked(move_done)
                                .disabled(busy)
                                .label("Move ticket to Done status when a worktree is archived")
                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    if let Some(DialogState {
                                        busy: false,
                                        dialog: Dialog::RepoSettings { draft, .. },
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        draft
                                            .edit_tracker_config(tracker)
                                            .move_to_done = Some(*checked);
                                        cx.notify();
                                    }
                                })),
                        )
                        .when(move_done, |s| {
                            let chips = state_chips(
                                "repo-linear-done-chip",
                                inputs.done_status.clone(),
                                done_val,
                                &state_names,
                                cx,
                            );
                            s.child(
                                div()
                                    .pl_5()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(label("Done status"))
                                    .child(field(&inputs.done_status))
                                    .children(chips),
                            )
                        })
                        .child(
                            Checkbox::new("repo-linear-auto-pickup")
                                .debug_selector(|| "repo-linear-auto-pickup".to_owned())
                                .small()
                                .checked(auto_pickup)
                                .disabled(busy)
                                .label(format!("Automatically pick up available {tracker} tickets"))
                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    let previously_configured = match &this.dialog {
                                        Some(DialogState {
                                            busy: false,
                                            dialog: Dialog::RepoSettings { repo, .. },
                                            ..
                                        }) => this
                                            .core
                                            .read(cx)
                                            .repo_settings
                                            .get(&repo.path)
                                            .and_then(|s| s.tracker_config(tracker))
                                            .is_some_and(LinearRepoConfig::is_auto_pickup_configured),
                                        _ => return,
                                    };
                                    if let Some(DialogState {
                                        busy: false,
                                        dialog: Dialog::RepoSettings { draft, scroll, .. },
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        let config = draft.edit_tracker_config(tracker);
                                        if *checked {
                                            config.auto_pickup = Some(true);
                                            scroll.scroll_to_bottom();
                                        } else {
                                            config.auto_pickup =
                                                if previously_configured { Some(false) } else { None };
                                        }
                                        cx.notify();
                                    }
                                })),
                        );

                    if auto_pickup {
                        let avail_chips = state_chips(
                            "repo-linear-available-chip",
                            inputs.available_status.clone(),
                            avail_val,
                            &state_names,
                            cx,
                        );
                        let mut scope_row = div().flex().flex_wrap().gap_1();
                        for option in LinearTicketScope::ALL {
                            let active = scope == option;
                            scope_row = scope_row.child(
                                Button::new(SharedString::from(format!(
                                    "repo-linear-scope-{}",
                                    option.label()
                                )))
                                .outline()
                                .xsmall()
                                .when(active, |btn| btn.primary())
                                .disabled(busy)
                                .label(option.label())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(DialogState {
                                        busy: false,
                                        dialog: Dialog::RepoSettings { draft, .. },
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        draft.edit_tracker_config(tracker).scope = Some(option);
                                        cx.notify();
                                    }
                                })),
                            );
                        }

                        let agent_choices: [(Option<AgentKind>, &'static str); 6] = [
                            (None, "Default"),
                            (Some(AgentKind::Claude), "Claude"),
                            (Some(AgentKind::Codex), "Codex"),
                            (Some(AgentKind::Pi), "Pi"),
                            (Some(AgentKind::Antigravity), "Antigravity"),
                            (Some(AgentKind::Vibe), "Mistral Vibe"),
                        ];
                        let mut agent_row = div().flex().flex_wrap().gap_1();
                        for (choice, text) in agent_choices {
                            let active = selected_agent == choice;
                            agent_row = agent_row.child(
                                Button::new(SharedString::from(format!(
                                    "repo-linear-agent-{text}"
                                )))
                                .outline()
                                .xsmall()
                                .when(active, |btn| btn.primary())
                                .disabled(busy)
                                .label(text)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(DialogState {
                                        busy: false,
                                        dialog: Dialog::RepoSettings { draft, .. },
                                        ..
                                    }) = &mut this.dialog
                                    {
                                        draft.edit_tracker_config(tracker).agent = choice;
                                        cx.notify();
                                    }
                                })),
                            );
                        }

                        section = section.child(
                            div()
                                .pl_5()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(label("Available status (only tickets in this status are picked up)"))
                                .child(field(&inputs.available_status))
                                .children(avail_chips)
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(label("Max concurrent tickets"))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .child(
                                                    Button::new("repo-linear-max-dec")
                                                        .debug_selector(|| {
                                                            "repo-linear-max-dec".to_owned()
                                                        })
                                                        .outline()
                                                        .xsmall()
                                                        .disabled(busy || max_concurrent <= 1)
                                                        .label("-")
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if let Some(DialogState {
                                                                busy: false,
                                                                dialog:
                                                                    Dialog::RepoSettings {
                                                                        draft, ..
                                                                    },
                                                                ..
                                                            }) = &mut this.dialog
                                                            {
                                                                let cfg =
                                                                    draft.edit_tracker_config(tracker);
                                                                let cur =
                                                                    cfg.effective_max_concurrent();
                                                                cfg.max_concurrent =
                                                                    Some(cur.saturating_sub(1).max(1));
                                                                cx.notify();
                                                            }
                                                        })),
                                                )
                                                .child(
                                                    div()
                                                        .min_w(px(24.))
                                                        .text_center()
                                                        .text_size(px(12.))
                                                        .child(max_concurrent.to_string()),
                                                )
                                                .child(
                                                    Button::new("repo-linear-max-inc")
                                                        .debug_selector(|| {
                                                            "repo-linear-max-inc".to_owned()
                                                        })
                                                        .outline()
                                                        .xsmall()
                                                        .disabled(
                                                            busy
                                                                || max_concurrent
                                                                    >= LinearRepoConfig::MAX_CONCURRENT_CAP,
                                                        )
                                                        .label("+")
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if let Some(DialogState {
                                                                busy: false,
                                                                dialog:
                                                                    Dialog::RepoSettings {
                                                                        draft, ..
                                                                    },
                                                                ..
                                                            }) = &mut this.dialog
                                                            {
                                                                let cfg =
                                                                    draft.edit_tracker_config(tracker);
                                                                let cur =
                                                                    cfg.effective_max_concurrent();
                                                                cfg.max_concurrent = Some(
                                                                    (cur + 1).min(
                                                                        LinearRepoConfig::MAX_CONCURRENT_CAP,
                                                                    ),
                                                                );
                                                                cx.notify();
                                                            }
                                                        })),
                                                ),
                                        ),
                                )
                                .child(label("Which tickets to pick up"))
                                .child(scope_row)
                                .child(label("Required label (optional)"))
                                .child(field(&inputs.label))
                                .child(label("Agent"))
                                .child(agent_row)
                                .child(
                                    Checkbox::new("repo-linear-request-pr")
                                        .debug_selector(|| "repo-linear-request-pr".to_owned())
                                        .small()
                                        .checked(request_pr)
                                        .disabled(busy)
                                        .label("Ask the agent to open a pull request when done")
                                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                            if let Some(DialogState {
                                                busy: false,
                                                dialog: Dialog::RepoSettings { draft, .. },
                                                ..
                                            }) = &mut this.dialog
                                            {
                                                draft
                                                    .edit_tracker_config(tracker)
                                                    .request_pr = Some(*checked);
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(label("Additional instructions (optional)"))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme::overlay())
                                        .child(if has_global_instructions {
                                            format!(
                                                "Appended to the initial agent prompt for tickets picked up automatically in this repository, after your global instructions from Settings → {tracker}."
                                            )
                                        } else {
                                            "Appended to the initial agent prompt for tickets picked up automatically in this repository.".to_owned()
                                        }),
                                )
                                .child(
                                    area(&inputs.extra_prompt, 96.)
                                        .debug_selector(|| "repo-linear-extra-prompt".to_owned()),
                                )
                                .when(!move_in_progress, |s| {
                                    let warning = if !move_done {
                                        "Moving to In Progress and Done are both disabled: tickets stay in Available after pickup and archive, so another machine—or Tempest after a restart—will pick them up again.".to_owned()
                                    } else {
                                        format!(
                                            "Moving to In Progress is disabled: {tracker} will not prevent another machine from picking up the same ticket."
                                        )
                                    };
                                    s.child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(theme::yellow())
                                            .child(warning),
                                    )
                                }),
                        );
                    }
                    section
                });
                let automatic_hosts = (!*scripts)
                    .then(|| self.render_automatic_hosts(repo, draft, busy, cx))
                    .flatten();
                let body = body
                    .when(!*scripts, |body| {
                        body.child(label("Worktree setup"))
                            .child(
                                Checkbox::new("repo-worktree-include")
                                    .debug_selector(|| "repo-worktree-include".to_owned())
                                    .small()
                                    .checked(draft.disable_worktree_include != Some(true))
                                    .disabled(busy)
                                    .label("Copy .worktreeinclude files into new worktrees")
                                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                        if let Some(DialogState {
                                            busy: false,
                                            dialog: Dialog::RepoSettings { draft, .. },
                                            ..
                                        }) = &mut this.dialog
                                        {
                                            draft.disable_worktree_include = Some(!*checked);
                                            cx.notify();
                                        }
                                    })),
                            )
                            .when(global_include_off, |body| {
                                body.child(
                                    div().text_size(px(11.)).text_color(theme::overlay()).child(
                                        "Currently turned off globally in Settings → General.",
                                    ),
                                )
                            })
                            .children(automatic_hosts)
                            .child(label("Language servers"))
                            .child(toggle(
                                "repo-lsp",
                                "Start language servers in this repository",
                                draft.disable_lsp != Some(true),
                                cx,
                                |settings, on| settings.disable_lsp = Some(!on),
                            ))
                            .children(tracker_section)
                    })
                    .into_any_element();
                let scrollable = div()
                    .id("repo-settings-body")
                    .flex_1()
                    .min_h_0()
                    .max_h(px(500.))
                    .overflow_y_scroll()
                    .track_scroll(scroll)
                    .pr_1()
                    .child(body)
                    .into_any_element();
                let title = if *scripts {
                    format!("Scripts for {}", repo.name)
                } else {
                    format!("Settings for {}", repo.name)
                };
                (title.into(), scrollable, "Save")
            }
            Dialog::Clone { url, repos, to } => {
                let body = self.render_clone_repo(url, repos, to, state.busy, cx);
                ("Clone Repository".into(), body, "Clone")
            }
            Dialog::CreateRepo { name, private, to } => {
                let body = self.render_create_repo(name, *private, to, state.busy, cx);
                ("New GitHub Repository".into(), body, "Create and Clone")
            }
            Dialog::AddHost { target, aliases, install } => {
                let mut chips = div().flex().flex_wrap().gap_1();
                for alias in aliases {
                    let (target, name) = (target.clone(), alias.clone());
                    chips = chips.child(
                        crate::vcs_view::button(
                            SharedString::from(format!("host-alias-{alias}")),
                            alias.clone(),
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                target.update(cx, |input, cx| {
                                    input.set_value(name.clone(), window, cx)
                                });
                                // Another host: whether it needs herdr-core is not known yet.
                                if let Some(state) = &mut this.dialog {
                                    state.error = None;
                                    if let Dialog::AddHost { install, .. } = &mut state.dialog {
                                        *install = false;
                                    }
                                }
                                cx.notify();
                            },
                        )),
                    );
                }
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_size(px(12.)).text_color(theme::overlay()).child(
                        "Terminals and agents can run on another machine you reach with ssh. \
                             Its keys, jump hosts and options stay in your ssh configuration.",
                    ))
                    .child(label("Host"))
                    .child(field(target))
                    .when(!aliases.is_empty(), |body| {
                        body.child(label("From ~/.ssh/config")).child(chips)
                    })
                    .into_any_element();
                ("Add SSH Host".into(), body, if *install { "Install and Add" } else { "Add" })
            }
            Dialog::AddHostFolder { machine, path, folders } => {
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Folder on that machine"))
                    .child(field(path))
                    .child(self.render_host_folder_list(machine, path, folders, cx))
                    .into_any_element();
                (format!("Add a Folder on {machine}").into(), body, "Add")
            }
            Dialog::ForwardHostPort { machine, port_input, open_in_browser, .. } => {
                let checked = *open_in_browser;
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Host loopback port (127.0.0.1 on the host)"))
                    .child(field(port_input))
                    .child(
                        gpui_kit::component::checkbox::Checkbox::new("forward-host-port-open-tab")
                            .small()
                            .checked(checked)
                            .label("Open in a browser tab")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(state) = &mut this.dialog
                                    && let Dialog::ForwardHostPort { open_in_browser, .. } =
                                        &mut state.dialog
                                {
                                    *open_in_browser = !*open_in_browser;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child("Binds on this Mac's loopback only (prefers the same port number; picks a free one if taken)."),
                    )
                    .into_any_element();
                (format!("Forward Port from {machine}").into(), body, "Forward")
            }
            Dialog::NewHostWorktree { machine, repo, name, branch } => {
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Name"))
                    .child(field(name))
                    .child(label("Branch"))
                    .child(field(branch))
                    .child(div().text_size(px(11.)).text_color(theme::overlay()).child(format!(
                        "A worktree of {repo}, made by git on {machine}. A new branch takes the worktree's name and starts from the remote's default branch."
                    )))
                    .into_any_element();
                (format!("New Worktree on {machine}").into(), body, "Create")
            }
            Dialog::MoveToHost(move_state) => {
                self.render_move_to_host_dialog(move_state, state.busy, cx)
            }
            Dialog::ConfirmContinueWithoutOmlx(fallback) => {
                self.render_confirm_continue_without_omlx_dialog(fallback)
            }
            Dialog::LinkPr { url, .. } => {
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Pull request address"))
                    .child(field(url))
                    .into_any_element();
                ("Link a Pull Request".into(), body, "Link")
            }
            Dialog::ReviewPr { number, .. } => {
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Pull request number"))
                    .child(field(number))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child("It is fetched and checked out into a worktree of its own."),
                    )
                    .into_any_element();
                ("Review a Pull Request".into(), body, "Check Out")
            }
            Dialog::Onboarding { root, programs } => {
                let mut body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child("Parallel coding agents, each in their own worktree."),
                    )
                    .child(label("Worktree Root"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().child(field(root)))
                            .child(
                                crate::vcs_view::button("onboarding-browse", "Browse…").on_click(
                                    cx.listener({
                                        let root = root.clone();
                                        move |this, _, window, cx| {
                                            this.browse_for_folder(root.clone(), window, cx)
                                        }
                                    }),
                                ),
                            ),
                    )
                    .child(label("Tools"));
                for (name, found, optional) in programs {
                    let (mark, colour, note) = match (found, optional) {
                        (true, _) => ("✓", theme::green(), ""),
                        (false, true) => ("–", theme::overlay(), "Not installed"),
                        (false, false) => ("✕", theme::red(), "Not found"),
                    };
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_size(px(12.))
                            .child(div().w(px(12.)).text_color(colour).child(mark))
                            .child(div().font_family(tempest_ui::theme::mono_font()).child(*name))
                            .child(div().flex_1())
                            .child(div().text_color(colour).child(note)),
                    );
                }
                ("Welcome to Tempest".into(), body.into_any_element(), "Get Started")
            }
            Dialog::ScriptParameters { choice, values, .. } => {
                let mut body = div().flex().flex_col().gap_2();
                for (parameter, value) in choice.parameters.iter().zip(values) {
                    let shown = if parameter.display_name.is_empty() {
                        parameter.name.clone()
                    } else {
                        parameter.display_name.clone()
                    };
                    body = body
                        .child(div().text_size(px(11.)).text_color(theme::subtext()).child(shown))
                        .child(field(value));
                }
                (format!("Run {}", choice.name).into(), body.into_any_element(), "Run")
            }
            Dialog::NewEntry { dir, folder, name } => {
                let shown = dir.rsplit('/').find(|part| !part.is_empty()).unwrap_or(dir).to_owned();
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("Name"))
                    .child(field(name))
                    .into_any_element();
                let what = if *folder { "Folder" } else { "File" };
                (format!("New {what} in {shown}").into(), body, "Create")
            }
            Dialog::OpenPr { worktree, vcs, bookmark, title, body, draft, uncommitted } => {
                let is_jj = *vcs == VcsType::Jj;
                let draft = *draft;
                let mut form = div().flex().flex_col().gap_2().child(
                    div().text_size(px(12.)).text_color(theme::overlay()).child(if is_jj {
                        "Set a bookmark and push to create a PR"
                    } else {
                        "Push current branch and create a PR"
                    }),
                );
                if *uncommitted > 0 {
                    form =
                        form
                            .child(div().text_size(px(12.)).text_color(theme::red()).child(format!(
                            "{uncommitted} uncommitted change{} will not be in the pull request.",
                            if *uncommitted == 1 { "" } else { "s" }
                        )));
                }
                if is_jj {
                    form = form.child(label("Bookmark")).child(field(bookmark));
                }
                let body = form
                    .child(label("Title"))
                    .child(field(title))
                    .child(label("Description"))
                    .child(
                        div()
                            .h(px(110.))
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .overflow_hidden()
                            .child(Textarea::new(body).appearance(false).h(px(110.))),
                    )
                    .child(
                        div()
                            .id("pr-draft")
                            .flex()
                            .items_center()
                            .gap_1()
                            .cursor_pointer()
                            .text_size(px(12.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(DialogState {
                                    dialog: Dialog::OpenPr { draft, .. },
                                    ..
                                }) = &mut this.dialog
                                {
                                    *draft = !*draft;
                                    cx.notify();
                                }
                            }))
                            .child(crate::vcs_view::check_box(draft))
                            .child("Open as a draft"),
                    )
                    .into_any_element();
                (format!("Open PR for {}", worktree.label()).into(), body, "Open PR")
            }
            Dialog::FanOut {
                repo,
                prompt,
                name,
                base_choice,
                branch,
                branches,
                current_worktree,
                contestants,
                scroll,
            } => {
                let busy = state.busy;
                let count = contestants.len();
                let (running, cap) = {
                    let core = self.core.read(cx);
                    (
                        core.active_agent_count(),
                        effective_agent_cap(core.config.max_concurrent_agents),
                    )
                };
                let over_cap = running.saturating_add(count) > cap;

                let cost_banner = div()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(if over_cap {
                        theme::red().opacity(0.6)
                    } else {
                        theme::yellow().opacity(0.45)
                    })
                    .bg(if over_cap {
                        theme::red().opacity(0.12)
                    } else {
                        theme::yellow().opacity(0.10)
                    })
                    .flex()
                    .items_start()
                    .gap_2()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .with_size(px(14.))
                            .text_color(if over_cap { theme::red() } else { theme::yellow() }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(11.))
                            .text_color(if over_cap { theme::red() } else { theme::subtext1() })
                            .child(format!(
                                "Starting {count} agents spends model quota {count}× over. Limit: {MIN_CONTESTANTS}–{MAX_CONTESTANTS} contestants (global concurrent cap: {cap}, {running} active now)."
                            )),
                    );

                let base_pill = |id: &'static str,
                                 text: String,
                                 choice: FanOutBaseChoice,
                                 enabled: bool,
                                 cx: &mut Context<Self>| {
                    let active = *base_choice == choice;
                    let button = Button::new(id)
                        .debug_selector(move || id.to_owned())
                        .xsmall()
                        .disabled(!enabled || busy)
                        .label(text)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(DialogState {
                                busy: false,
                                dialog: Dialog::FanOut { base_choice, .. },
                                ..
                            }) = &mut this.dialog
                            {
                                *base_choice = choice;
                                cx.notify();
                            }
                        }));
                    if active { button.primary() } else { button.outline() }
                };

                let head_label = current_worktree
                    .as_ref()
                    .map(|wt| format!("Current head ({})", wt.name))
                    .unwrap_or_else(|| "Current head".to_owned());

                let base_row = div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(base_pill(
                        "fan-out-base-trunk",
                        "Trunk".into(),
                        FanOutBaseChoice::Trunk,
                        true,
                        cx,
                    ))
                    .child(base_pill(
                        "fan-out-base-head",
                        head_label,
                        FanOutBaseChoice::CurrentHead,
                        current_worktree.is_some(),
                        cx,
                    ))
                    .child(base_pill(
                        "fan-out-base-branch",
                        "Branch / ref".into(),
                        FanOutBaseChoice::Branch,
                        true,
                        cx,
                    ));

                let typed_branch = branch.read(cx).value();
                let typed_branch = typed_branch.trim();
                let branch_picker = (*base_choice == FanOutBaseChoice::Branch).then(|| {
                    div().flex().flex_col().gap_1p5().child(field(branch)).children(
                        branch_suggestions(
                            branches.iter().map(String::as_str),
                            typed_branch,
                            branch,
                            cx,
                        ),
                    )
                });

                let mut rows_col = div().flex().flex_col().gap_2();
                for (row_idx, row) in contestants.iter().enumerate() {
                    let mut kind_pills = div().flex().items_center().gap_1();
                    for kind in AgentKind::ALL {
                        let selected = row.agent == kind;
                        let pill_id = format!("fan-out-kind-{row_idx}-{}", kind.as_str());
                        let selector = pill_id.clone();
                        let button = Button::new(SharedString::from(pill_id))
                            .debug_selector(move || selector.clone())
                            .xsmall()
                            .disabled(busy)
                            .label(kind.default_label())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(DialogState {
                                    busy: false,
                                    dialog: Dialog::FanOut { contestants, .. },
                                    ..
                                }) = &mut this.dialog
                                    && let Some(target) = contestants.get_mut(row_idx)
                                {
                                    target.agent = kind;
                                    cx.notify();
                                }
                            }));
                        kind_pills = kind_pills.child(if selected {
                            button.primary()
                        } else {
                            button.outline()
                        });
                    }
                    rows_col =
                        rows_col.child(
                            div()
                                .p_2()
                                .rounded_md()
                                .border_1()
                                .border_color(theme::surface1())
                                .bg(theme::mantle())
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(kind_pills)
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "fan-out-remove-{row_idx}"
                                            )))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::X)
                                            .tooltip("Remove contestant")
                                            .disabled(busy || count <= MIN_CONTESTANTS)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.fan_out_remove_contestant(row_idx, cx);
                                            })),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(div().flex_1().child(field(&row.model)))
                                        .child(div().w(px(120.)).child(field(&row.effort))),
                                ),
                        );
                }

                let body = div()
                    .id("fan-out-dialog-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(scroll)
                    .pr_1()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(cost_banner)
                    .child(label("Prompt"))
                    .child(
                        div()
                            .h(px(88.))
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .overflow_hidden()
                            .child(Textarea::new(prompt).appearance(false).h(px(88.))),
                    )
                    .child(label("Run name (optional)"))
                    .child(field(name))
                    .child(label("Base commit"))
                    .child(base_row)
                    .children(branch_picker)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::subtext())
                                    .child(format!("Contestants ({count}/{MAX_CONTESTANTS})")),
                            )
                            .child(
                                Button::new("fan-out-add-contestant")
                                    .debug_selector(|| "fan-out-add-contestant".to_owned())
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .label("Add contestant")
                                    .disabled(busy || count >= MAX_CONTESTANTS)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.fan_out_add_contestant(window, cx);
                                    })),
                            ),
                    )
                    .child(rows_col)
                    .into_any_element();
                (format!("Run with Several Agents in {}", repo.name).into(), body, "Start Run")
            }
            Dialog::LinearAutoNotConfigured { repo } => {
                let body = div()
                    .debug_selector(|| "linear-auto-not-configured-dialog".to_owned())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::text())
                            .child(format!(
                                "Automatic pickup of tickets is not configured for {} yet.",
                                repo.name
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(
                                "Enable it in Repository Settings to choose the tracker they are in (Linear or ptrack), your team, workflow statuses, concurrency limit, and agent.",
                            ),
                    )
                    .into_any_element();
                ("Automatic Ticket Pickup".into(), body, "Open Repository Settings")
            }
        };

        let is_tall = matches!(
            state.dialog,
            Dialog::RepoSettings { .. } | Dialog::FanOut { .. } | Dialog::MoveToHost(_)
        );
        // These scroll in a window too short for them.
        let shrinks = matches!(state.dialog, Dialog::Clone { .. } | Dialog::CreateRepo { .. });
        let card = div()
            .track_focus(&state.focus)
            .w(match &state.dialog {
                _ if is_tall => px(580.),
                // Room for its row of tabs, or for a repository's description.
                Dialog::New { .. } | Dialog::Clone { .. } => px(490.),
                _ => px(440.),
            })
            .when(is_tall, |card| card.max_h_full())
            .when(shrinks, |card| card.min_h_0())
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex_none()
                    .text_size(px(14.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(body)
            .children(state.error.clone().map(|error| {
                div().flex_none().text_size(px(12.)).text_color(theme::red()).child(error)
            }))
            .child({
                let pending = matches!(
                    &state.dialog,
                    Dialog::Archive { branch: ArchiveBranchState::Pending, .. }
                        | Dialog::ArchiveHost { probe: HostArchiveProbe::Pending, .. }
                ) || matches!(
                    &state.dialog,
                    Dialog::MoveToHost(move_state) if move_state.preflight_loading
                );
                let dirty_unconfirmed = matches!(
                    &state.dialog,
                    Dialog::Archive { dirty_warning: Some(_), dirty_confirmed: false, .. }
                ) || matches!(
                    &state.dialog,
                    Dialog::MoveToHost(move_state) if self.move_dialog_disabled(move_state, cx)
                );
                let has_keep_queue = matches!(
                    &state.dialog,
                    Dialog::Archive { keep_queue, .. } if !keep_queue.is_empty()
                );
                let confirm_label = if state.busy {
                    "Working…"
                } else if pending {
                    "Checking…"
                } else {
                    confirm
                };
                div()
                    .flex_none()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .when(has_keep_queue && !state.busy, |row| {
                        row.child(self.button(
                            "dialog-skip",
                            "Skip",
                            false,
                            cx,
                            |this, window, cx| {
                                if let Some(DialogState {
                                    busy: false,
                                    dialog: Dialog::Archive { keep_context, keep_queue, .. },
                                    ..
                                }) = this.dialog.take()
                                    && let Some(ctx) = keep_context
                                {
                                    this.advance_keep_queue(ctx, keep_queue, window, cx);
                                }
                            },
                        ))
                    })
                    .child(self.button("dialog-cancel", "Cancel", false, cx, |this, window, cx| {
                        this.close_dialog(window, cx)
                    }))
                    .child(
                        div()
                            .when(state.busy || pending || dirty_unconfirmed, |el| el.opacity(0.5))
                            .child(self.button(
                                "dialog-confirm",
                                confirm_label,
                                true,
                                cx,
                                |this, window, cx| this.submit_dialog(window, cx),
                            )),
                    )
            });

        Some(
            div()
                .absolute()
                .inset_0()
                .h_full()
                .flex()
                .items_start()
                .justify_center()
                .when(is_tall || shrinks, |backdrop| backdrop.py_6())
                .when(!is_tall && !shrinks, |backdrop| backdrop.pt(px(120.)))
                .when(shrinks, |backdrop| {
                    // As far down as the others, while there is the room.
                    backdrop
                        .flex_col()
                        .items_center()
                        .justify_start()
                        .child(div().h(px(96.)).flex_shrink(1000.))
                })
                .bg(gpui_kit::black().opacity(0.4))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                )
                .child(card)
                .into_any_element(),
        )
    }

    /// The menu shown by right-clicking a repository.
    pub(super) fn render_repo_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (position, repo) = self.repo_menu.as_ref()?;
        let item = |id: &'static str, label: &'static str, danger: bool| {
            div()
                .id(id)
                .px_3()
                .py_1p5()
                .text_size(px(12.))
                .cursor_pointer()
                .when(danger, |item| item.text_color(theme::red()))
                .hover(|style| style.bg(theme::surface1()))
                .child(label)
        };
        let (new_in, refresh, remove) = (repo.id.clone(), repo.id.clone(), repo.clone());
        let managed = repo.clone();
        // The tracker automatic pickup is on for, and whether it is paused.
        let pickup = {
            let core = self.core.read(cx);
            core.repo_settings
                .get(&repo.path)
                .and_then(RepoSettings::auto_pickup)
                .map(|(tracker, _)| (tracker, core.auto_pickup_paused(tracker)))
        };
        let list = div()
            .min_w(px(180.))
            .py_1()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::surface0())
            .shadow_xl()
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.repo_menu = None;
                cx.notify();
            }))
            .child(item("repo-new-worktree", "New Worktree…", false).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.repo_menu = None;
                    this.open_new_worktree(&new_in, window, cx);
                },
            )))
            .children(pickup.map(|(tracker, paused)| {
                if paused {
                    return div()
                        .id("repo-check-tickets-paused")
                        .px_3()
                        .py_1p5()
                        .text_size(px(12.))
                        .text_color(theme::overlay())
                        .child(format!("Check for {tracker} Tickets (paused)"));
                }
                let repo_path = repo.path.clone();
                let label = match tracker {
                    IssueTracker::Linear => "Check for Linear Tickets",
                    IssueTracker::Ptrack => "Check for ptrack Tickets",
                };
                item("repo-check-tickets", label, false).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.repo_menu = None;
                        this.core.update(cx, |core, cx| {
                            core.trigger_linear_pickup_for_repo(&repo_path, true, cx);
                        });
                    },
                ))
            }))
            .child(item("repo-settings", "Repository Settings…", false).on_click(cx.listener({
                let repo = repo.clone();
                move |this, _, window, cx| {
                    this.repo_menu = None;
                    this.open_repo_settings(repo.clone(), window, cx);
                }
            })))
            .child(item("repo-worktree-manager", "Worktree Manager", false).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.repo_menu = None;
                    this.open_worktree_manager(window, cx);
                    if let Some(view) = this.worktree_manager_view() {
                        view.update(cx, |view, cx| view.show_repo(&managed.id, cx));
                    }
                },
            )))
            .child(item("repo-architecture", "Architecture", false).on_click(cx.listener({
                let root = repo.path.clone();
                move |this, _, window, cx| {
                    this.repo_menu = None;
                    this.open_architecture(root.clone(), None, window, cx);
                }
            })))
            .child(item("repo-refresh", "Refresh Worktrees", false).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.repo_menu = None;
                    this.refresh_repo_worktrees(refresh.clone(), cx);
                },
            )))
            .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
            .child(item("repo-remove", "Remove Repository", true).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.repo_menu = None;
                    this.remove_repository(remove.clone(), window, cx);
                },
            )));
        Some(
            deferred(anchored().position(*position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }

    /// Edit a repository's settings: worktree scripts, worktree setup and
    /// language servers.
    pub(super) fn open_repo_settings(
        &mut self,
        repo: SourceRepo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_repo_dialog(repo, false, false, window, cx);
    }

    /// Open a repository's settings scrolled directly to its issue tracker.
    pub(super) fn open_repo_settings_tracker(
        &mut self,
        repo: SourceRepo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_repo_dialog(repo, false, true, window, cx);
    }

    /// Show another tracker's settings in Repository Settings, and use it from
    /// when they are saved.
    fn choose_repo_tracker(&mut self, choice: IssueTracker, cx: &mut Context<Self>) {
        if let Some(DialogState {
            busy: false,
            error,
            dialog: Dialog::RepoSettings { draft, tracker, .. },
            ..
        }) = &mut self.dialog
        {
            *tracker = choice;
            draft.issue_tracker = Some(choice);
            *error = None;
            self.core.update(cx, |core, cx| core.load_tracker_teams(choice, cx));
            cx.notify();
        }
    }

    /// Show the settings of the only tracker connected, in a repository that
    /// has not chosen one, unless one is picked or filled in first. The
    /// sign-ins are in the Keychain, so they are not read on this thread.
    fn suggest_repo_tracker(&mut self, cx: &mut Context<Self>) {
        let Some(dialog_id) = self.dialog.as_ref().map(|state| state.id) else {
            return;
        };
        let trackers = self.core.read(cx).trackers.clone();
        cx.spawn(async move |this, cx| {
            let suggested = cx
                .background_executor()
                .spawn(
                    async move { tempest_linear::tracker_of(&trackers, &RepoSettings::default()) },
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState {
                    id,
                    busy: false,
                    dialog: Dialog::RepoSettings { draft, tracker, tracker_inputs, .. },
                    ..
                }) = &mut this.dialog
                    && *id == dialog_id
                    && *tracker != suggested
                    && draft.issue_tracker.is_none()
                    && tracker_inputs[*tracker]
                        .read(draft.tracker_config(*tracker).cloned(), cx)
                        .normalized()
                        .is_none()
                {
                    *tracker = suggested;
                    this.core.update(cx, |core, cx| core.load_tracker_teams(suggested, cx));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Run → Manage Scripts…: which scripts Run Script offers, and the
    /// repository's custom scripts.
    pub(super) fn open_manage_scripts(
        &mut self,
        repo: SourceRepo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_repo_dialog(repo, true, false, window, cx);
    }

    fn open_repo_dialog(
        &mut self,
        repo: SourceRepo,
        scripts: bool,
        scroll_to_tracker: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft =
            Box::new(self.core.read(cx).repo_settings.get(&repo.path).cloned().unwrap_or_default());
        let repo_path = repo.path.clone();
        let area = |text: &str, hint: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            let text = text.to_owned();
            cx.new(|cx| {
                let mut state = TextareaState::new(window, cx).placeholder(hint);
                state.set_value(text, window, cx);
                state
            })
        };
        let prepare = area(&draft.prepare_script, "e.g. npm install", window, cx);
        let archive = area(&draft.archive_script, "e.g. docker compose down", window, cx);
        let input = |text: Option<&str>,
                     hint: &'static str,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            let text = text.unwrap_or_default().to_owned();
            cx.new(|cx| {
                let mut state = InputState::new(window, cx).placeholder(hint);
                if !text.is_empty() {
                    state.set_value(text, window, cx);
                }
                state
            })
        };
        let mut inputs = |config: Option<&LinearRepoConfig>| LinearRepoInputs {
            team_key: input(
                config.and_then(|l| l.team_key.as_deref()),
                "e.g. TEM (any team)",
                window,
                cx,
            ),
            label: input(
                config.and_then(|l| l.label.as_deref()),
                "e.g. agent (optional)",
                window,
                cx,
            ),
            available_status: input(
                config.and_then(|l| l.available_status.as_deref()),
                LinearRepoConfig::DEFAULT_AVAILABLE_STATUS,
                window,
                cx,
            ),
            in_progress_status: input(
                config.and_then(|l| l.in_progress_status.as_deref()),
                LinearRepoConfig::DEFAULT_IN_PROGRESS_STATUS,
                window,
                cx,
            ),
            done_status: input(
                config.and_then(|l| l.done_status.as_deref()),
                LinearRepoConfig::DEFAULT_DONE_STATUS,
                window,
                cx,
            ),
            extra_prompt: area(
                config.and_then(|l| l.extra_prompt.as_deref()).unwrap_or_default(),
                "e.g. Run cargo test before committing, or follow repository guidelines.",
                window,
                cx,
            ),
        };
        let chosen = draft.chosen_tracker().is_some();
        let tracker = draft.tracker();
        let tracker_inputs = Box::new(PerTracker {
            linear: inputs(draft.linear.as_ref()),
            ptrack: inputs(draft.ptrack.as_ref()),
        });
        let scroll = gpui_kit::ScrollHandle::new();
        if scroll_to_tracker && !scripts {
            scroll.scroll_to_bottom();
        }
        self.open_dialog(
            Dialog::RepoSettings {
                repo,
                scripts,
                draft,
                prepare,
                archive,
                tracker,
                tracker_inputs,
                script_editor: None,
                scroll,
                declared: Vec::new(),
            },
            window,
            cx,
        );
        if !scripts {
            self.core.update(cx, |core, cx| core.load_tracker_teams(tracker, cx));
            if !chosen {
                self.suggest_repo_tracker(cx);
            }
            return;
        }
        // What the build files declare, so that single scripts can be
        // hidden. Reading them is not for the main thread.
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move {
                    use tempest_core::scripts;
                    let dir = std::path::Path::new(&repo_path);
                    let named = |source: &'static str, found: Vec<scripts::Script>| {
                        found.into_iter().map(move |script| (source, script.name))
                    };
                    let all: Vec<(&'static str, String)> =
                        named("package.json", scripts::package_scripts(dir))
                            .chain(named("Maven", scripts::maven_scripts(dir)))
                            .chain(named("Gradle", scripts::gradle_scripts(dir)))
                            .chain(named("Justfile", scripts::just_scripts(dir)))
                            .collect();
                    (repo_path, all)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState {
                    dialog: Dialog::RepoSettings { repo, declared, .. }, ..
                }) = &mut this.dialog
                    && repo.path == found.0
                {
                    *declared = found.1;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn subscribe_script_input(
        &mut self,
        input: &Entity<InputState>,
        affects_test_run: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe_in(input, window, move |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                if let Some(DialogState {
                    dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                    ..
                }) = &mut this.dialog
                {
                    editor.error = None;
                    if affects_test_run
                        && matches!(
                            editor.test_run,
                            Some(
                                TestRunState::Stopped
                                    | TestRunState::Finished { .. }
                                    | TestRunState::Failed(_)
                            )
                        )
                    {
                        editor.test_run = None;
                    }
                }
                cx.notify();
            }
        })
        .detach();
    }

    fn subscribe_script_textarea(
        &mut self,
        textarea: &Entity<TextareaState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe_in(textarea, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                if let Some(DialogState {
                    dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                    ..
                }) = &mut this.dialog
                {
                    editor.error = None;
                    if matches!(
                        editor.test_run,
                        Some(
                            TestRunState::Stopped
                                | TestRunState::Finished { .. }
                                | TestRunState::Failed(_)
                        )
                    ) {
                        editor.test_run = None;
                    }
                }
                cx.notify();
            }
        })
        .detach();
    }

    fn new_script_editor(
        &mut self,
        initial: Option<tempest_core::config::CustomScript>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Box<ScriptEditorState> {
        let (
            editing_id,
            initial_name,
            from_file,
            initial_command,
            initial_file,
            initial_params,
            output_behavior,
        ) = match initial {
            Some(script) => {
                let from_file = script.script_path.as_deref().is_some_and(|path| !path.is_empty());
                let output_behavior = script.effective_output_behavior();
                let params: Vec<(String, String)> = script
                    .parameters
                    .unwrap_or_default()
                    .into_iter()
                    .map(|p| (p.display_name, p.name))
                    .collect();
                (
                    Some(script.id),
                    script.name,
                    from_file,
                    script.script,
                    script.script_path.unwrap_or_default(),
                    params,
                    output_behavior,
                )
            }
            None => (
                None,
                String::new(),
                false,
                String::new(),
                String::new(),
                Vec::new(),
                ScriptOutputBehavior::KeepOpen,
            ),
        };
        let name = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("e.g. Lint & Fix");
            if !initial_name.is_empty() {
                input.set_value(initial_name, window, cx);
            }
            input
        });
        let command = cx.new(|cx| {
            let mut area = TextareaState::new(window, cx).placeholder("e.g. npm run lint -- --fix");
            if !initial_command.is_empty() {
                area.set_value(initial_command, window, cx);
            }
            area
        });
        let file = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder("/path/to/script.sh, or one in the worktree");
            if !initial_file.is_empty() {
                input.set_value(initial_file, window, cx);
            }
            input
        });
        self.subscribe_script_input(&name, false, window, cx);
        self.subscribe_script_textarea(&command, window, cx);
        self.subscribe_script_input(&file, true, window, cx);

        let mut parameters = Vec::with_capacity(initial_params.len());
        for (display, var_name) in initial_params {
            let display_name = cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder("Display Name");
                if !display.is_empty() {
                    input.set_value(display, window, cx);
                }
                input
            });
            let param_name = cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder("ENV_VAR");
                if !var_name.is_empty() {
                    input.set_value(var_name, window, cx);
                }
                input
            });
            self.subscribe_script_input(&display_name, false, window, cx);
            self.subscribe_script_input(&param_name, false, window, cx);
            parameters.push(ScriptParameterRow { display_name, name: param_name });
        }

        name.update(cx, |input, cx| input.focus(window, cx));
        Box::new(ScriptEditorState {
            editing_id,
            name,
            from_file,
            command,
            file,
            parameters,
            output_behavior,
            error: None,
            test_run: None,
        })
    }

    /// Where Test Run runs a script of a repository: the selected folder on
    /// a host when its repository there is linked to this one (Manage
    /// Scripts was opened from it), else [`Self::repo_worktree`].
    fn test_run_worktree(&self, repo_path: &str, cx: &gpui_kit::App) -> Option<String> {
        let core = self.core.read(cx);
        let linked_host = self.selected.as_ref().filter(|selected| {
            tempest_core::hosts::is_host_path(selected)
                && core
                    .host_folders
                    .repo_of(selected)
                    .is_some_and(|repo| repo.local_repo.as_deref() == Some(repo_path))
        });
        linked_host.cloned().or_else(|| self.repo_worktree(repo_path, cx))
    }

    /// The worktree to run or resolve relative script files in for a repository:
    /// the selected worktree if it belongs to `repo_path`, else the repository's
    /// first registered worktree.
    fn repo_worktree(&self, repo_path: &str, cx: &gpui_kit::App) -> Option<String> {
        let core = self.core.read(cx);
        self.selected
            .as_ref()
            .filter(|selected| {
                core.worktrees
                    .values()
                    .flatten()
                    .any(|worktree| &worktree.path == *selected && worktree.repo_path == repo_path)
            })
            .cloned()
            .or_else(|| {
                core.worktrees
                    .values()
                    .flatten()
                    .find(|worktree| worktree.repo_path == repo_path)
                    .map(|worktree| worktree.path.clone())
            })
    }

    /// Open the in-place form to add a new custom script.
    pub(super) fn open_new_custom_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(
            &self.dialog,
            Some(DialogState { busy: false, dialog: Dialog::RepoSettings { .. }, .. })
        ) {
            return;
        }
        let editor = self.new_script_editor(None, window, cx);
        if let Some(DialogState {
            busy: false,
            dialog: Dialog::RepoSettings { script_editor, scroll, .. },
            error,
            ..
        }) = &mut self.dialog
        {
            *script_editor = Some(editor);
            *error = None;
            scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    /// Open the in-place form populated with an existing custom script.
    pub(super) fn open_edit_custom_script(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = match &self.dialog {
            Some(DialogState {
                busy: false, dialog: Dialog::RepoSettings { draft, .. }, ..
            }) => draft.custom_scripts.as_ref().and_then(|scripts| scripts.get(index)).cloned(),
            _ => None,
        };
        let Some(script) = existing else {
            return;
        };
        let editor = self.new_script_editor(Some(script), window, cx);
        if let Some(DialogState {
            busy: false,
            dialog: Dialog::RepoSettings { script_editor, scroll, .. },
            error,
            ..
        }) = &mut self.dialog
        {
            *script_editor = Some(editor);
            *error = None;
            scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    /// Remove a custom script from the repository settings draft; if it is
    /// currently open in the in-place editor, close the editor too.
    pub(super) fn remove_custom_script(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(DialogState {
            focus,
            busy: false,
            dialog: Dialog::RepoSettings { draft, script_editor, .. },
            ..
        }) = &mut self.dialog
            && let Some(scripts) = &mut draft.custom_scripts
            && index < scripts.len()
        {
            let removed = scripts.remove(index);
            if script_editor.as_ref().and_then(|editor| editor.editing_id.as_deref())
                == Some(removed.id.as_str())
            {
                let focus = focus.clone();
                *script_editor = None;
                focus.focus(window, cx);
            }
            cx.notify();
        }
    }

    /// Switch the in-place script editor between inline command and script file.
    pub(super) fn set_custom_script_mode(&mut self, from_file: bool, cx: &mut Context<Self>) {
        if let Some(DialogState {
            busy: false,
            dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
            ..
        }) = &mut self.dialog
            && editor.from_file != from_file
        {
            editor.from_file = from_file;
            editor.error = None;
            if !matches!(
                editor.test_run,
                Some(TestRunState::Starting { .. } | TestRunState::Running { .. })
            ) {
                editor.test_run = None;
            }
            cx.notify();
        }
    }

    /// Switch how the custom script's Run pane behaves on start and completion.
    pub(super) fn set_custom_script_output_behavior(
        &mut self,
        behavior: ScriptOutputBehavior,
        cx: &mut Context<Self>,
    ) {
        if let Some(DialogState {
            busy: false,
            dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
            ..
        }) = &mut self.dialog
            && editor.output_behavior != behavior
        {
            editor.output_behavior = behavior;
            editor.error = None;
            cx.notify();
        }
    }

    /// Append a blank parameter row to the in-place script editor.
    pub(super) fn add_custom_script_parameter(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(
            &self.dialog,
            Some(DialogState {
                busy: false,
                dialog: Dialog::RepoSettings { script_editor: Some(_), .. },
                ..
            })
        ) {
            return;
        }
        let display_name = cx.new(|cx| InputState::new(window, cx).placeholder("Display Name"));
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("ENV_VAR"));
        self.subscribe_script_input(&display_name, false, window, cx);
        self.subscribe_script_input(&name, false, window, cx);
        display_name.update(cx, |input, cx| input.focus(window, cx));
        if let Some(DialogState {
            busy: false,
            dialog: Dialog::RepoSettings { script_editor: Some(editor), scroll, .. },
            ..
        }) = &mut self.dialog
        {
            editor.parameters.push(ScriptParameterRow { display_name, name });
            editor.error = None;
            scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    /// Remove a parameter row from the in-place script editor.
    pub(super) fn remove_custom_script_parameter(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(DialogState {
            busy: false,
            dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
            ..
        }) = &mut self.dialog
            && index < editor.parameters.len()
        {
            editor.parameters.remove(index);
            editor.error = None;
            cx.notify();
        }
    }

    /// Validate and stage the in-place script editor into the dialog's draft.
    pub(super) fn commit_custom_script(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let extracted = match &self.dialog {
            Some(DialogState {
                busy: false,
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) => Some((editor.editing_id.clone(), read_script_editor(editor, cx))),
            _ => None,
        };
        let Some((editing_id, values)) = extracted else {
            return false;
        };
        let script_draft = values.as_draft();
        let result = if let Some(DialogState {
            busy: false,
            dialog: Dialog::RepoSettings { draft, .. },
            ..
        }) = &mut self.dialog
        {
            upsert_custom_script(
                &mut draft.custom_scripts,
                editing_id.as_deref(),
                &script_draft,
                uuid::Uuid::new_v4().to_string(),
                &tempest_core::config::home_dir(),
            )
        } else {
            return false;
        };
        match result {
            Ok(()) => {
                if let Some(DialogState {
                    focus,
                    dialog: Dialog::RepoSettings { script_editor, .. },
                    error,
                    ..
                }) = &mut self.dialog
                {
                    let focus = focus.clone();
                    *script_editor = None;
                    *error = None;
                    focus.focus(window, cx);
                }
                cx.notify();
                true
            }
            Err(message) => {
                if let Some(DialogState {
                    dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                    ..
                }) = &mut self.dialog
                {
                    editor.error = Some(message);
                }
                cx.notify();
                false
            }
        }
    }

    /// Run the unsaved custom script draft in the Run pane without closing
    /// Repository Settings.
    pub(super) fn test_run_custom_script(&mut self, cx: &mut Context<Self>) {
        let extracted = match &self.dialog {
            Some(DialogState {
                busy: false,
                dialog: Dialog::RepoSettings { repo, script_editor: Some(editor), .. },
                ..
            }) => {
                if matches!(
                    editor.test_run,
                    Some(TestRunState::Starting { .. } | TestRunState::Running { .. })
                ) {
                    return;
                }
                Some((
                    repo.path.clone(),
                    current_launched_target(editor, cx),
                    read_script_editor(editor, cx),
                ))
            }
            _ => None,
        };
        let Some((repo_path, launched, values)) = extracted else {
            return;
        };
        let draft = CustomScriptDraft {
            name: &values.name,
            from_file: values.from_file,
            command: &values.command,
            file_path: &values.file_path,
            parameters: &[],
            output_behavior: values.output_behavior,
        };
        if !draft_has_script(&draft) {
            return;
        }
        let Some(worktree_path) = self.test_run_worktree(&repo_path, cx) else {
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &mut self.dialog
            {
                editor.test_run =
                    Some(TestRunState::Failed("No worktree available to run in".to_owned()));
            }
            cx.notify();
            return;
        };
        if self.selected.as_deref() != Some(worktree_path.as_str()) {
            self.ensure_worktree_tree(&worktree_path, cx);
            self.selected = Some(worktree_path.clone());
        }

        let label = {
            let trimmed = values.name.trim();
            if trimmed.is_empty() { "Test Run".to_owned() } else { trimmed.to_owned() }
        };
        // Test Run always opens the Run pane visibly and keeps it open so the
        // author can inspect the draft's output regardless of its completion mode.
        let choice = ScriptChoice {
            source: "Custom",
            name: label,
            script: (!values.from_file && !values.command.trim().is_empty())
                .then_some(values.command),
            script_path: values
                .from_file
                .then(|| kept_script_path(&values.file_path, &tempest_core::config::home_dir()))
                .filter(|path| !path.is_empty()),
            parameters: Vec::new(),
            output_behavior: ScriptOutputBehavior::KeepOpen,
        };
        match self.start_script(worktree_path.clone(), choice, BTreeMap::new(), cx) {
            Some(tab_id) => {
                if let Some(DialogState {
                    dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                    ..
                }) = &mut self.dialog
                {
                    editor.test_run =
                        Some(TestRunState::Starting { worktree: worktree_path, tab_id, launched });
                }
            }
            None => {
                if let Some(DialogState {
                    dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                    ..
                }) = &mut self.dialog
                {
                    editor.test_run =
                        Some(TestRunState::Failed("Could not start script".to_owned()));
                }
            }
        }
        cx.notify();
    }

    /// Stop or cancel the active Test Run from inside the script editor.
    pub(super) fn stop_test_run(&mut self, cx: &mut Context<Self>) {
        let current = match &self.dialog {
            Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) => Some(current_launched_target(editor, cx)),
            _ => None,
        };
        let action = match &mut self.dialog {
            Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) => match &mut editor.test_run {
                Some(TestRunState::Starting { tab_id, launched, .. }) => {
                    let id = tab_id.clone();
                    let stale = current.as_ref() != Some(launched);
                    editor.test_run = if stale { None } else { Some(TestRunState::Stopped) };
                    Some((None, id))
                }
                Some(TestRunState::Running { worktree, tab_id, stop_requested, .. }) => {
                    *stop_requested = true;
                    Some((Some(worktree.clone()), tab_id.clone()))
                }
                _ => None,
            },
            _ => None,
        };
        match action {
            Some((None, tab_id)) => {
                self.core.update(cx, |core, _| core.cancel_pending_run(&tab_id));
                cx.notify();
            }
            Some((Some(worktree), tab_id)) => {
                self.stop_run_tab(&worktree, &tab_id, cx);
                cx.notify();
            }
            None => {}
        }
    }

    pub(super) fn on_test_run_started(
        &mut self,
        worktree: &str,
        tab_id: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(DialogState {
            dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
            ..
        }) = &mut self.dialog
            && let Some(TestRunState::Starting { tab_id: id, launched, .. }) = &editor.test_run
            && id == tab_id
        {
            editor.test_run = Some(TestRunState::Running {
                worktree: worktree.to_owned(),
                tab_id: tab_id.to_owned(),
                launched: launched.clone(),
                stop_requested: false,
            });
            cx.notify();
        }
    }

    pub(super) fn on_test_run_exited(
        &mut self,
        tab_id: &str,
        exit_code: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let current = match &self.dialog {
            Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) => Some(current_launched_target(editor, cx)),
            _ => None,
        };
        if let Some(DialogState {
            dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
            ..
        }) = &mut self.dialog
        {
            let next = match &editor.test_run {
                Some(TestRunState::Starting { tab_id: id, launched, .. }) if id == tab_id => {
                    if current.as_ref() != Some(launched) {
                        None
                    } else {
                        match exit_code {
                            Some(code) => Some(TestRunState::Finished { exit_code: code }),
                            None => Some(TestRunState::Failed("Failed to start".to_owned())),
                        }
                    }
                }
                Some(TestRunState::Running { tab_id: id, launched, stop_requested, .. })
                    if id == tab_id =>
                {
                    if current.as_ref() != Some(launched) {
                        None
                    } else if *stop_requested {
                        Some(TestRunState::Stopped)
                    } else {
                        match exit_code {
                            Some(code) => Some(TestRunState::Finished { exit_code: code }),
                            None => Some(TestRunState::Failed("Failed to start".to_owned())),
                        }
                    }
                }
                _ => return,
            };
            editor.test_run = next;
            cx.notify();
        }
    }

    pub(super) fn on_test_run_failed(
        &mut self,
        tab_id: &str,
        message: &str,
        cx: &mut Context<Self>,
    ) {
        let current = match &self.dialog {
            Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) => Some(current_launched_target(editor, cx)),
            _ => None,
        };
        if let Some(DialogState {
            dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
            ..
        }) = &mut self.dialog
        {
            let next = match &editor.test_run {
                Some(
                    TestRunState::Starting { tab_id: id, launched, .. }
                    | TestRunState::Running { tab_id: id, launched, .. },
                ) if id == tab_id => {
                    if current.as_ref() != Some(launched) {
                        None
                    } else {
                        Some(TestRunState::Failed(message.to_owned()))
                    }
                }
                _ => return,
            };
            editor.test_run = next;
            cx.notify();
        }
    }

    /// Let the user pick a folder in the system's own panel, and put its
    /// path in an input.
    fn browse_for_folder(
        &mut self,
        input: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chosen = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = input.update_in(cx, |input, window, cx| {
                input.set_value(path.to_string_lossy().into_owned(), window, cx);
            });
        })
        .detach();
    }

    /// Let the user pick a file in the system's own panel, and put its
    /// path in an input.
    fn browse_for_file(
        &mut self,
        input: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chosen = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = input.update_in(cx, |input, window, cx| {
                input.set_value(path.to_string_lossy().into_owned(), window, cx);
            });
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState {
                    dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                    ..
                }) = &mut this.dialog
                {
                    editor.error = None;
                    if matches!(
                        editor.test_run,
                        Some(
                            TestRunState::Stopped
                                | TestRunState::Finished { .. }
                                | TestRunState::Failed(_)
                        )
                    ) {
                        editor.test_run = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Open a custom script's file in an editor tab, making it first if
    /// it is not there yet. A path that is not absolute is in the
    /// worktree, where the script is run from; one kept with a `~` is
    /// in the home directory.
    pub(super) fn edit_script_file(
        &mut self,
        repo_path: &str,
        script_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let home = tempest_core::config::home_dir();
        let kept = kept_script_path(&script_path, &home);
        let worktree = self.repo_worktree(repo_path, cx);
        let (file, target_worktree) = if std::path::Path::new(&kept).is_absolute() {
            (std::path::PathBuf::from(&kept), worktree)
        } else {
            let Some(worktree) = worktree else {
                self.notice.set("No worktree available for this repository".to_owned());
                cx.notify();
                return;
            };
            (tempest_core::scripts::script_file(&script_path, &worktree, &home), Some(worktree))
        };
        cx.spawn_in(window, async move |this, cx| {
            let made = {
                let file = file.clone();
                cx.background_executor()
                    .spawn(async move { tempest_core::scripts::ensure_script_file(&file) })
                    .await
            };
            let _ = this.update_in(cx, |this, window, cx| match made {
                Ok(()) => {
                    if let Some(worktree) = target_worktree
                        && this.selected.as_deref() != Some(worktree.as_str())
                        && this
                            .core
                            .read(cx)
                            .worktrees
                            .values()
                            .flatten()
                            .any(|w| w.path == worktree)
                    {
                        this.select_worktree(&worktree, window, cx);
                    }
                    this.open_file(&file.to_string_lossy(), None, None, window, cx);
                }
                Err(error) => {
                    this.notice.set(format!("Could not make {}: {error}", file.display()));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Ask version control again which worktrees a repository has.
    pub(super) fn refresh_repo_worktrees(&mut self, repo_id: String, cx: &mut Context<Self>) {
        let Some(manager) = self.core.read(cx).manager.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let id = repo_id.clone();
            let worktrees = cx
                .background_executor()
                .spawn(async move { manager.lock().refresh_worktrees(&id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.core.update(cx, |core, cx| {
                    core.worktrees.insert(repo_id, worktrees);
                    core.refresh_sidebar_info(cx);
                    cx.notify();
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Take a repository out of Tempest, once the user has agreed. Its
    /// files, and its worktrees on disk, are left as they are.
    pub(super) fn remove_repository(
        &mut self,
        repo: SourceRepo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.core.read(cx).manager.clone() else {
            return;
        };
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            &format!("Remove “{}” from Tempest?", repo.name),
            Some("The repository and its worktrees stay on disk."),
            &["Remove", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let id = repo.id.clone();
            let removed = cx
                .background_executor()
                .spawn(async move {
                    let mut manager = manager.lock();
                    let manager_worktree_paths = manager.all_repo_worktree_paths(&id);
                    manager.remove_repo(&id).map(|()| (manager.repos(), manager_worktree_paths))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match removed {
                    Ok((repos, manager_worktree_paths)) => {
                        let gone_paths: Vec<String> = this.core.update(cx, |core, cx| {
                            let gone = core.worktrees.remove(&repo.id).unwrap_or_default();
                            let mut paths: Vec<String> =
                                gone.iter().map(|w| w.path.clone()).collect();
                            for path in manager_worktree_paths {
                                if !paths.contains(&path) {
                                    paths.push(path);
                                }
                            }
                            for path in core.forget_repo_cloud_worktrees(&repo.path, cx) {
                                if !paths.contains(&path) {
                                    paths.push(path);
                                }
                            }
                            for path in &paths {
                                core.forget_run_pane(path, cx);
                                if !core.is_listed_worktree(path) {
                                    core.forget_pr_worktree_state(path);
                                    core.unbind_pr_watches_for_worktree(path, cx);
                                }
                            }
                            core.repos = repos;
                            if let Some(session) = &mut core.session {
                                session.forget_repo_worktree_order(&repo.path);
                                core.schedule_save(cx);
                            }
                            // Its counterparts on hosts are listed under their hosts again.
                            let affected_machines: Vec<String> = core
                                .host_folders
                                .repos_linked_to(&repo.path)
                                .map(|r| r.machine.clone())
                                .collect();
                            if core.host_folders.unlink_local_repo(&repo.path) {
                                for machine in affected_machines {
                                    core.bump_host_launch_epoch(&machine);
                                }
                                core.save_host_folders(cx);
                            }
                            let other_views: Vec<_> = core
                                .windows
                                .iter()
                                .filter(|w| w.id != this.window_id)
                                .map(|w| w.view.clone())
                                .collect();
                            for win in &mut core.windows {
                                if win.worktree.as_ref().is_some_and(|w| paths.contains(w)) {
                                    win.worktree = None;
                                }
                            }
                            if !other_views.is_empty() {
                                let gone = paths.clone();
                                cx.defer(move |cx| {
                                    for view in other_views {
                                        let _ = view.update(cx, |app, cx| {
                                            if app
                                                .selected
                                                .as_ref()
                                                .is_some_and(|w| gone.contains(w))
                                            {
                                                app.selected = None;
                                                cx.notify();
                                            }
                                        });
                                    }
                                });
                            }
                            cx.notify();
                            paths
                        });
                        if this.selected.as_ref().is_some_and(|w| gone_paths.contains(w)) {
                            this.selected = None;
                        }
                    }
                    Err(error) => {
                        this.notice.set(format!("Could not remove {}: {}", repo.name, error.0))
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.context_menu.as_ref()?;
        let item = |id: &'static str, label: &'static str, danger: bool| {
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .px_3()
                .py_1p5()
                .text_size(px(12.))
                .cursor_pointer()
                .when(danger, |item| item.text_color(theme::red()))
                .hover(|style| style.bg(theme::surface1()))
                .child(label)
        };
        let is_default = menu.worktree.name == "default";
        let (rename_target, archive_target) = (menu.worktree.clone(), menu.worktree.clone());
        let title_target = menu.worktree.clone();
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
                this.context_menu = None;
                cx.notify();
            }));
        // Open the worktree's directory in whatever is installed.
        let (installed_apps, branch) = {
            let core = self.core.read(cx);
            (
                core.installed_apps.clone(),
                core.sidebar_info
                    .get(&menu.worktree.path)
                    .and_then(|info| info.bookmark_name.clone()),
            )
        };
        for app in &installed_apps {
            let (id, target) = (app.id, menu.worktree.path.clone());
            list = list.child(
                div()
                    .id(SharedString::from(format!("menu-open-{id}")))
                    .px_3()
                    .py_1p5()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::surface1()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.context_menu = None;
                        this.open_worktree_in(id, &target, window, cx);
                    }))
                    .child(format!("Open in {}", app.name)),
            );
        }
        if !installed_apps.is_empty() {
            list = list.child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()));
        }
        // The branch the sidebar shows, already read in the background; a
        // detached HEAD or a change with no bookmark has none to copy.
        if let Some(branch) = branch {
            list = list.child(item("menu-copy-branch", "Copy Branch Name", false).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.context_menu = None;
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(branch.clone()));
                    cx.notify();
                }),
            ));
        }
        let hide_target = menu.worktree.path.clone();
        let is_hidden = self.is_worktree_hidden(&hide_target, cx);
        list = list.child(
            item("menu-hide", if is_hidden { "Show in Sidebar" } else { "Hide in Sidebar" }, false)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.context_menu = None;
                    this.set_worktree_hidden(&hide_target, !is_hidden, cx);
                })),
        );
        let mute_target = menu.worktree.path.clone();
        let mute_label = if self.core.read(cx).is_worktree_muted(&mute_target) {
            "Unmute Notifications"
        } else {
            "Mute Notifications"
        };
        list = list.child(item("menu-mute", mute_label, false).on_click(cx.listener(
            move |this, _, _, cx| {
                this.context_menu = None;
                this.core.update(cx, |core, cx| core.toggle_worktree_muted(&mute_target, cx));
            },
        )));
        let moved_record = self.core.read(cx).moved_worktrees.get(&menu.worktree.path).cloned();
        if self.can_show_move_to_host_menu(&menu.worktree, cx) {
            let move_wt = menu.worktree.clone();
            list = list.child(item("menu-move-to-host", "Move Worktree to Host…", false).on_click(
                cx.listener(move |this, _, window, cx| {
                    this.context_menu = None;
                    this.open_move_worktree_to_host(move_wt.clone(), window, cx);
                }),
            ));
        }
        if let Some(moved) = moved_record {
            let jump_path = menu.worktree.path.clone();
            let clear_path = menu.worktree.path.clone();
            list = list
                .child(
                    div()
                        .id("menu-jump-moved-host")
                        .px_3()
                        .py_1p5()
                        .text_size(px(12.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::surface1()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.context_menu = None;
                            this.jump_to_moved_host_worktree(&jump_path, window, cx);
                        }))
                        .child(format!("Open on {}", moved.machine)),
                )
                .child(item("menu-clear-moved", "Clear Moved Status", false).on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.context_menu = None;
                        this.clear_moved_worktree_mark(&clear_path, cx);
                    }),
                ));
        }
        list = list
            .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
            // What it is called here, which any worktree can be given.
            .child(item("menu-title", "Rename…", false).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.open_title_worktree(title_target.clone(), window, cx)
                },
            )));
        if is_default {
            // The repository's own directory can be neither moved nor archived.
            list = list.child(
                div()
                    .px_3()
                    .py_1p5()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Default worktree"),
            );
        } else {
            list = list
                .child(item("menu-rename", "Rename Directory…", false).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.open_rename_worktree(rename_target.clone(), window, cx)
                    },
                )))
                .child(div().h(px(1.)).mx_2().my_1().bg(theme::surface1()))
                .child(item("menu-archive", "Archive…", true).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.open_archive_worktree(archive_target.clone(), window, cx)
                    },
                )));
        }
        Some(
            deferred(anchored().position(menu.position).child(list))
                .with_priority(2)
                .into_any_element(),
        )
    }
}

/// Where a repository's settings keep the names of scripts not to offer.
fn hidden_scripts<'a>(settings: &'a mut RepoSettings, source: &str) -> &'a mut Option<Vec<String>> {
    match source {
        "Maven" => &mut settings.hidden_maven_scripts,
        "Gradle" => &mut settings.hidden_gradle_scripts,
        "Justfile" => &mut settings.hidden_just_scripts,
        _ => &mut settings.hidden_package_scripts,
    }
}

/// The scripts of one kind that the build files declare, each to click:
/// a hidden one is struck through and is not offered by Run.
fn declared_scripts(
    source: &'static str,
    declared: &[(&'static str, String)],
    draft: &RepoSettings,
    cx: &mut Context<AppView>,
) -> Option<AnyElement> {
    let names: Vec<&String> =
        declared.iter().filter(|(from, _)| *from == source).map(|(_, name)| name).collect();
    if names.is_empty() {
        return None;
    }
    let mut draft_copy = draft.clone();
    let hidden = hidden_scripts(&mut draft_copy, source).clone().unwrap_or_default();
    let mut row = div().pl_6().flex().flex_wrap().gap_1();
    for name in names {
        let is_hidden = hidden.contains(name);
        let clicked = name.clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("repo-script-{source}-{name}")))
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .cursor_pointer()
                .text_size(px(11.))
                .border_1()
                .border_color(theme::surface1())
                .when(is_hidden, |chip| chip.line_through().text_color(theme::overlay()))
                .hover(|style| style.bg(theme::surface1()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(DialogState {
                        dialog: Dialog::RepoSettings { draft, .. }, ..
                    }) = &mut this.dialog
                    {
                        let list = hidden_scripts(draft, source);
                        let names = list.get_or_insert_with(Vec::new);
                        match names.iter().position(|hidden| *hidden == clicked) {
                            Some(index) => {
                                names.remove(index);
                            }
                            None => names.push(clicked.clone()),
                        }
                        if names.is_empty() {
                            *list = None;
                        }
                        cx.notify();
                    }
                }))
                .child(name.clone()),
        );
    }
    Some(row.into_any_element())
}

/// Whether one of the in-place script editor's single-line text fields is focused.
fn script_editor_input_focused(
    editor: &ScriptEditorState,
    window: &Window,
    cx: &Context<AppView>,
) -> bool {
    editor.name.read(cx).focus_handle(cx).is_focused(window)
        || editor.file.read(cx).focus_handle(cx).is_focused(window)
        || editor.parameters.iter().any(|row| {
            row.display_name.read(cx).focus_handle(cx).is_focused(window)
                || row.name.read(cx).focus_handle(cx).is_focused(window)
        })
}

/// The executable target of the script editor as it currently stands.
fn current_launched_target(editor: &ScriptEditorState, cx: &Context<AppView>) -> LaunchedTarget {
    let target = if editor.from_file {
        kept_script_path(&editor.file.read(cx).value(), &tempest_core::config::home_dir())
    } else {
        editor.command.read(cx).value().to_string()
    };
    LaunchedTarget { from_file: editor.from_file, target }
}

struct ScriptEditorValues {
    name: String,
    from_file: bool,
    command: String,
    file_path: String,
    parameters: Vec<(String, String)>,
    output_behavior: ScriptOutputBehavior,
}

impl ScriptEditorValues {
    fn as_draft(&self) -> CustomScriptDraft<'_> {
        CustomScriptDraft {
            name: &self.name,
            from_file: self.from_file,
            command: &self.command,
            file_path: &self.file_path,
            parameters: &self.parameters,
            output_behavior: self.output_behavior,
        }
    }
}

/// Read the current values of the in-place custom script editor.
fn read_script_editor(editor: &ScriptEditorState, cx: &Context<AppView>) -> ScriptEditorValues {
    let name = editor.name.read(cx).value().to_string();
    let command = editor.command.read(cx).value().to_string();
    let file_path = editor.file.read(cx).value().to_string();
    let parameters = editor
        .parameters
        .iter()
        .map(|row| {
            (row.display_name.read(cx).value().to_string(), row.name.read(cx).value().to_string())
        })
        .collect();
    ScriptEditorValues {
        name,
        from_file: editor.from_file,
        command,
        file_path,
        parameters,
        output_behavior: editor.output_behavior,
    }
}

/// The existing branches that match what has been typed, to pick from.
/// Nothing is listed once the text is a branch's whole name.
fn branch_suggestions<'a>(
    branches: impl IntoIterator<Item = &'a str>,
    typed: &str,
    input: &Entity<InputState>,
    cx: &mut Context<AppView>,
) -> Option<AnyElement> {
    const SHOWN: usize = 6;
    let matching = matching_branches(branches, typed);
    if matching.is_empty() || matching == [typed] {
        return None;
    }
    let mut list = div()
        .flex()
        .flex_col()
        .rounded_md()
        .border_1()
        .border_color(theme::surface1())
        .overflow_hidden();
    for (index, name) in matching.iter().take(SHOWN).enumerate() {
        let (input, chosen) = (input.clone(), (*name).to_owned());
        list = list.child(
            div()
                .id(SharedString::from(format!("branch-suggestion-{index}")))
                .debug_selector(move || format!("branch-suggestion-{index}"))
                .px_2()
                .py_1()
                .text_size(px(12.))
                .cursor_pointer()
                .hover(|style| style.bg(theme::surface1()))
                .on_click(cx.listener(move |_, _, window, cx| {
                    input.update(cx, |input, cx| {
                        input.set_value(chosen.clone(), window, cx);
                        input.focus(window, cx);
                    });
                    cx.notify();
                }))
                .child((*name).to_owned()),
        );
    }
    if matching.len() > SHOWN {
        list = list.child(
            div()
                .px_2()
                .py_1()
                .text_size(px(11.))
                .text_color(theme::overlay())
                .child(format!("{} more: keep typing", matching.len() - SHOWN)),
        );
    }
    Some(list.into_any_element())
}

/// Branches whose names contain what was typed, whatever the case: those
/// that start with it first, then the rest, each in the order given.
fn matching_branches<'a>(branches: impl IntoIterator<Item = &'a str>, typed: &str) -> Vec<&'a str> {
    let wanted = typed.trim().to_lowercase();
    let (mut starting, mut containing) = (Vec::new(), Vec::new());
    for name in branches {
        let lower = name.to_lowercase();
        if lower.starts_with(&wanted) {
            starting.push(name);
        } else if lower.contains(&wanted) {
            containing.push(name);
        }
    }
    starting.extend(containing);
    starting
}

impl AppCore {
    /// List a repository that was added, in every window. `settings` are those
    /// saved for it: it may have been here before.
    pub(super) fn show_added_repo(
        &mut self,
        repo: SourceRepo,
        worktrees: Vec<Worktree>,
        settings: RepoSettings,
        cx: &mut Context<Self>,
    ) {
        if !self.repos.iter().any(|existing| existing.id == repo.id) {
            self.repos.push(repo.clone());
        }
        self.repo_settings.insert(repo.path, settings);
        self.worktrees.insert(repo.id, worktrees);
        self.refresh_sidebar_info(cx);
        cx.notify();
    }

    /// Where the issues for From Issue (GitHub) or a tracker come from;
    /// `None` for the other modes.
    pub(super) fn issue_provider(
        &self,
        mode: NewWorktreeMode,
    ) -> Option<Box<dyn tempest_core::issue::IssueProvider>> {
        match mode {
            NewWorktreeMode::Issue => {
                Some(Box::new(tempest_core::issue::GithubIssueProvider::new(self.pr_tools())))
            }
            NewWorktreeMode::Tracker(tracker) => Some(Box::new(self.trackers[tracker].clone())),
            NewWorktreeMode::Blank | NewWorktreeMode::Pr | NewWorktreeMode::Cloud => None,
        }
    }

    /// Carry a renamed worktree's layout, selection and saved state to its new
    /// path. Its issue and PR checkout links are not among them: what was moved
    /// on disk counts.
    pub(super) fn worktree_moved(
        &mut self,
        old_path: &str,
        new_path: &str,
        cx: &mut Context<Self>,
    ) {
        // Scripts started in the old directory cannot follow a rename; end
        // them and withdraw their banners instead of leaving an orphan pane.
        self.forget_run_pane(old_path, cx);
        self.replace_undos.remove(old_path);
        if let Some(tree) = self.trees.remove(old_path) {
            self.trees.insert(new_path.to_owned(), tree);
        }
        if let Some(info) = self.sidebar_info.remove(old_path) {
            self.sidebar_info.insert(new_path.to_owned(), info);
        }
        self.rename_pr_watch_worktree(old_path, new_path, cx);
        if self.moved_worktrees.rename_local(old_path, new_path) {
            self.save_moved_worktrees(cx);
        }
        for win in &mut self.windows {
            if win.worktree.as_deref() == Some(old_path) {
                win.worktree = Some(new_path.to_owned());
            }
        }
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let (old_owned, new_owned) = (old_path.to_owned(), new_path.to_owned());
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |app, cx| {
                    for map in [&mut app.focused_panes, &mut app.maximized_panes] {
                        if let Some(value) = map.remove(&old_owned) {
                            map.insert(new_owned.clone(), value);
                        }
                    }
                    if app.selected.as_deref() == Some(old_owned.as_str()) {
                        app.selected = Some(new_owned.clone());
                    }
                    cx.notify();
                });
            }
        });
        if let Some(session) = &mut self.session {
            session.migrate_worktree_path(old_path, new_path);
        }
        self.schedule_save(cx);
        cx.notify();
    }

    /// Archive a worktree without asking: stop its terminals, remove it, and
    /// delete `expected_branch` if given. `work` says what of the worktree may
    /// be lost; a notice tells of one that is kept for it.
    pub(super) fn archive_worktree_now(
        &mut self,
        worktree: Worktree,
        expected_branch: Option<BranchAt>,
        work: UnsavedWork,
        cx: &mut Context<Self>,
    ) {
        drop(self.try_archive_worktree(worktree, expected_branch, work, ArchiveScript::Run, cx));
    }

    /// As [`Self::archive_worktree_now`], for a caller that goes by how it ends.
    pub(super) fn try_archive_worktree(
        &mut self,
        worktree: Worktree,
        expected_branch: Option<BranchAt>,
        work: UnsavedWork,
        script: ArchiveScript,
        cx: &mut Context<Self>,
    ) -> ArchiveEnd {
        if let Some(error) = self.kept_for_nested(&worktree) {
            self.show_notice(error, cx);
            return oneshot::channel().1;
        }
        self.remove_worktree_now(worktree, expected_branch, work, script, None, cx)
    }

    /// Why a worktree is kept if it holds others. Asked first by the dialogs;
    /// checked again for every other way in (the pull request watch archives
    /// on its own). Removing the directory would remove the worktrees inside
    /// it with their work.
    fn kept_for_nested(&self, worktree: &Worktree) -> Option<String> {
        let nested: Vec<String> = self
            .worktrees
            .values()
            .flatten()
            .filter(|other| holds(&worktree.path, &other.path))
            .map(|other| other.name.clone())
            .collect();
        (!nested.is_empty()).then(|| {
            format!("Kept {}: it holds other worktrees ({}).", worktree.name, nested.join(", "))
        })
    }

    /// As [`Self::archive_worktree_now`]. A dialog that asked for it (by view +
    /// id) is closed, or shows what went wrong.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn archive_worktree_now_checked(
        &mut self,
        worktree: Worktree,
        expected_branch: Option<BranchAt>,
        dialog: Option<(gpui_kit::WeakEntity<AppView>, u64)>,
        from_keep: bool,
        work: UnsavedWork,
        script: ArchiveScript,
        expected_identity: Option<WorktreeIdentity>,
        keep_context: Option<KeepContext>,
        cx: &mut Context<Self>,
    ) {
        let Some(manager) = self.manager.clone() else {
            return;
        };
        if let Some(error) = self.kept_for_nested(&worktree) {
            if let Some((view, _)) = dialog {
                cx.defer(move |cx| {
                    let _ = view.update(cx, |app, cx| app.fail_dialog(error, cx));
                });
            } else {
                self.show_notice(error, cx);
            }
            return;
        }

        // For regular archive, stop terminals up front so nothing holds the
        // directory open while it is removed. For "Keep this one", run two-phase
        // teardown: Phase 1 verifies identity & runs any archive script, then we
        // re-check authoritative busy/unsaved-editor quiescence on the main
        // thread BEFORE Phase 2 commits removal and forgets the worktree.
        if from_keep {
            let (Some(expected_identity), Some(keep_context)) = (expected_identity, keep_context)
            else {
                let msg =
                    "Cannot delete this worktree from Keep: its creation identity was not recorded."
                        .to_owned();
                if let Some((view, _)) = dialog {
                    cx.defer(move |cx| {
                        let _ = view.update(cx, |app, cx| app.fail_dialog(msg, cx));
                    });
                } else {
                    self.show_notice(msg, cx);
                }
                return;
            };
            let (may_lose_changes, may_lose_commits) = work.agreed();
            let host = self.host.clone();
            let paths = self.paths.clone();
            let live_mode = self.live;
            #[cfg(test)]
            let post_lock_busy_probe = self.keep_post_lock_busy_probe.clone();
            #[cfg(test)]
            let phase2_gate = self.keep_phase2_gate.take();
            cx.spawn(async move |this, cx| {
                // Phase 1 (off main thread): verify both winner & sibling
                // identities, run archive script, re-verify both identities,
                // and query authoritative herdr-core agent state.
                let phase1 = {
                    let manager = manager.clone();
                    let worktree = worktree.clone();
                    let expected_identity = expected_identity.clone();
                    let keep_context = keep_context.clone();
                    let host = host.clone();
                    let paths = paths.clone();
                    cx.background_executor()
                        .spawn(async move {
                            let client = host.as_ref().map(|host| host.client().clone());
                            keep_context.check_winner(client.as_ref()).map_err(VcsError::new)?;
                            let script_ran = {
                                let manager = manager.lock();
                                manager.prepare_archive_worktree_checked(
                                    &worktree.id,
                                    &expected_identity,
                                    script,
                                )?
                            };
                            let kept = |error| NotArchived::new(VcsError::new(error), script_ran);
                            keep_context.check_winner(client.as_ref()).map_err(kept)?;
                            let hc_busy = if let Some(session_host) = &host {
                                let caller = tempest_control::service::Caller {
                                    agent_id: None,
                                    worktree_path: Some(worktree.path.clone()),
                                    cwd: worktree.path.clone(),
                                    hc_terminal: None,
                                    host: None,
                                };
                                let control = tempest_control::service::Control::new(
                                    session_host.client().clone(),
                                    paths,
                                    caller,
                                );
                                // Fail closed on any live local agent or if herdr-core
                                // cannot establish quiescence.
                                control
                                    .has_live_local_agent_in_worktree(&worktree.path)
                                    .unwrap_or(true)
                            } else if live_mode {
                                return Err(NotArchived::new(
                                    VcsError::new(
                                        "Cannot delete this worktree from Keep without a connected terminal session (herdr-core).",
                                    ),
                                    script_ran,
                                ));
                            } else {
                                false
                            };
                            Ok::<_, NotArchived>((hc_busy, script_ran))
                        })
                        .await
                };

                // Quiescence gate on main thread AFTER archive script, BEFORE destructive commit.
                let (hc_busy, script_ran) = match phase1 {
                    Ok(looked) => looked,
                    Err(kept) => {
                        Self::finish_archive_worktree(this, worktree, Err(kept), dialog, None, cx);
                        return;
                    }
                };
                if let Some((view, dialog_id)) = dialog.as_ref() {
                    let dialog_check = view
                        .read_with(cx, |app, _| {
                            let same = app.dialog.as_ref().is_some_and(|s| s.id == *dialog_id);
                            (same, app.keep_generation)
                        })
                        .ok();
                    let Some((same_dialog, generation)) = dialog_check else {
                        return;
                    };
                    if !same_dialog {
                        return;
                    }
                    if generation != keep_context.generation {
                        let msg = "Stopped cleanup: this Keep operation is no longer current.";
                        let kept = Err(NotArchived::new(VcsError::new(msg), script_ran));
                        Self::finish_archive_worktree(this, worktree, kept, dialog, None, cx);
                        return;
                    }
                }
                let gate_result: Result<_, String> = this
                    .update(cx, |core, cx| {
                        if core.keep_run_generation(&keep_context.run_id)
                            != keep_context.run_generation
                        {
                            return Err(
                                "Stopped cleanup: another Keep operation superseded this one."
                                    .to_owned(),
                            );
                        }
                        if !keep_context.winner_is_listed(core) {
                            return Err(format!(
                                "Stopped cleanup: kept worktree {} is missing or was replaced.",
                                keep_context.winner_name
                            ));
                        }
                        if hc_busy || core.is_worktree_agent_busy(&worktree.path) {
                            return Err(
                                "Cannot delete this worktree: it still has a running or busy agent. Stop the agent first."
                                    .to_owned(),
                            );
                        }
                        if core.has_unsaved_editors_in_worktree(&worktree.path, cx) {
                            return Err(
                                "Cannot delete this worktree: it gained unsaved editor changes while preparing deletion."
                                    .to_owned(),
                            );
                        }
                        if core
                            .worktrees
                            .values()
                            .flatten()
                            .any(|other| holds(&worktree.path, &other.path))
                        {
                            return Err(format!(
                                "Kept {}: it holds other worktrees.",
                                worktree.name
                            ));
                        }
                        let wt_epoch = core.worktree_editor_epoch(&worktree.path);
                        let baseline_wt_epoch = wt_epoch.load(Ordering::Acquire);
                        let (watches, baseline_epochs, deferred_editors) =
                            core.editor_change_watches_in_worktree(&worktree.path, cx);
                        core.mark_keep_deleting(worktree.path.clone());
                        let guard_registry = core.worktree_guard_registry.clone();
                        Ok((
                            wt_epoch,
                            baseline_wt_epoch,
                            watches,
                            baseline_epochs,
                            deferred_editors,
                            guard_registry,
                        ))
                    })
                    .unwrap_or_else(|_| Err("Window closed.".to_owned()));
                let (
                    wt_epoch,
                    baseline_wt_epoch,
                    mut editor_watches,
                    baseline_editor_epochs,
                    deferred_editors,
                    guard_registry,
                ) = match gate_result {
                    Ok(tuple) => tuple,
                    Err(err) => {
                        let kept = Err(NotArchived::new(VcsError::new(err), script_ran));
                        Self::finish_archive_worktree(this, worktree, kept, dialog, None, cx);
                        return;
                    }
                };

                // Phase 2 (off main thread): acquire `manager.lock()`, the
                // exclusive per-worktree archive lock, and the `fan-out-runs.json`
                // lock FIRST, then re-verify winner designation, winner identity,
                // sibling identity, cross-thread editor dirty/change-epoch flags,
                // authoritative local herdr-core agent quiescence, and clean status
                // before committing removal.
                let archived = {
                    let worktree = worktree.clone();
                    let keep_context = keep_context.clone();
                    cx.background_executor()
                        .spawn(async move {
                            let canon_wt = std::fs::canonicalize(&worktree.path).ok();
                            if let Some(canon) = &canon_wt {
                                guard_registry
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert_canon_root(worktree.path.clone(), canon.clone());
                            }
                            #[cfg(test)]
                            if let Some((entered_tx, release_rx)) = phase2_gate {
                                let _ = entered_tx.send(());
                                let _ = release_rx.await;
                            }
                            let mut manager = manager.lock();
                            let _archive_lock =
                                tempest_core::fan_out::acquire_worktree_archive_lock(
                                    &paths,
                                    &worktree.path,
                                )
                                .map_err(|err| {
                                    VcsError::new(format!(
                                        "Could not lock {} for deletion: {err}",
                                        worktree.name
                                    ))
                                })?;
                            if let Some(canon_wt) = &canon_wt {
                                for (cached_canon, raw_path, dirty, epoch_atom, baseline) in
                                    deferred_editors
                                {
                                    let resolved = cached_canon.or_else(|| {
                                        crate::editor_view::canonicalize_or_ancestor(&raw_path)
                                    });
                                    if resolved.as_ref().is_some_and(|p| p.starts_with(canon_wt)) {
                                        editor_watches.push((dirty, epoch_atom, baseline));
                                    }
                                }
                            }
                            let (_runs_lock, store) =
                                tempest_core::fan_out::FanOutStore::read_locked(&paths).map_err(
                                    |err| {
                                        VcsError::new(format!(
                                            "Stopped cleanup: could not verify kept contestant ({err})."
                                        ))
                                    },
                                )?;
                            if store
                                .find(&keep_context.run_id)
                                .and_then(|r| r.kept_worktree_path.as_deref())
                                != Some(keep_context.winner_path.as_str())
                            {
                                return Err(VcsError::new(
                                    "Stopped cleanup: another Keep operation changed the kept contestant.",
                                ));
                            }
                            if !keep_context
                                .winner_identity
                                .matches(std::path::Path::new(&keep_context.winner_path))
                            {
                                return Err(VcsError::new(format!(
                                    "Stopped cleanup: kept worktree {} is missing or was replaced.",
                                    keep_context.winner_name
                                )));
                            }
                            if !expected_identity.matches(std::path::Path::new(&worktree.path)) {
                                return Err(VcsError::new(format!(
                                    "Refused to remove {}: directory identity changed before removal.",
                                    worktree.name
                                )));
                            }
                            let editors_changed = || {
                                wt_epoch.load(Ordering::Acquire) != baseline_wt_epoch
                                    || editor_watches.iter().any(|(dirty, epoch, baseline)| {
                                        dirty.load(Ordering::Acquire)
                                            || epoch.load(Ordering::Acquire) != *baseline
                                    })
                            };
                            if editors_changed() {
                                return Err(VcsError::new(
                                    "Cannot delete this worktree: an open editor was modified or saved before removal.",
                                ));
                            }
                            #[cfg(test)]
                            if let Some(probe) = post_lock_busy_probe
                                && probe(&worktree.path)
                            {
                                return Err(VcsError::new(
                                    "Cannot delete this worktree: its agent is still running or busy.",
                                ));
                            }
                            if let Some(session_host) = &host {
                                let caller = tempest_control::service::Caller {
                                    agent_id: None,
                                    worktree_path: Some(worktree.path.clone()),
                                    cwd: worktree.path.clone(),
                                    hc_terminal: None,
                                    host: None,
                                };
                                let control = tempest_control::service::Control::new(
                                    session_host.client().clone(),
                                    paths,
                                    caller,
                                );
                                match control.has_live_local_agent_in_worktree(&worktree.path) {
                                    Ok(true) => {
                                        return Err(VcsError::new(
                                            "Cannot delete this worktree: it still has a running or busy agent. Stop the agent first.",
                                        ));
                                    }
                                    Err(err) => {
                                        return Err(VcsError::new(format!(
                                            "Cannot delete this worktree: could not verify agent status ({}).",
                                            err.message
                                        )));
                                    }
                                    Ok(false) => {}
                                }
                            } else if live_mode {
                                return Err(VcsError::new(
                                    "Cannot delete this worktree from Keep without a connected terminal session (herdr-core).",
                                ));
                            }
                            if !may_lose_changes
                                && manager.worktree_has_uncommitted_changes(&worktree.id)?
                            {
                                return Err(VcsError::new(DIRTY_WORKTREE_ERROR));
                            }
                            // Without anything to lose it is not forced, and
                            // this is looked for right before the removal.
                            if may_lose_changes
                                && !may_lose_commits
                                && manager.worktree_has_commits_only_in_submodules(&worktree.id)?
                            {
                                return Err(VcsError::new(SUBMODULE_COMMITS_ERROR));
                            }
                            if editors_changed() {
                                return Err(VcsError::new(
                                    "Cannot delete this worktree: an open editor was modified or saved before removal.",
                                ));
                            }
                            let archived = manager.commit_archive_worktree_checked(
                                &worktree.id,
                                expected_branch.as_ref(),
                                may_lose_changes,
                                may_lose_commits,
                                &expected_identity,
                                script_ran,
                            );
                            let archived = match archived {
                                Ok(archived) => archived,
                                Err(kept) => return Ok(Err(kept)),
                            };
                            let repo_id = tempest_core::worktree::stable_id(&worktree.repo_path);
                            let worktrees = manager.worktrees(&repo_id);
                            Ok::<_, VcsError>(Ok(ArchiveOutcome {
                                repo_id,
                                worktrees,
                                archived,
                                ticket_warning: None,
                                done_ticket: None,
                            }))
                        })
                        .await
                };

                Self::finish_archive_worktree(
                    this,
                    worktree,
                    archived.map_err(|error| NotArchived::new(error, script_ran)).flatten(),
                    dialog,
                    Some(baseline_editor_epochs),
                    cx,
                );
            })
            .detach();
            cx.notify();
            return;
        }

        // Changes made since the dialog looked are found here while the
        // worktree still has its tabs. Without a dialog, the caller has just
        // looked, and nothing may come between that and the tabs being ended.
        let (changes, submodules) = work.agreed();
        if dialog.is_none() || (changes && submodules) {
            drop(self.remove_worktree_now(worktree, expected_branch, work, script, dialog, cx));
            return;
        }
        cx.spawn(async move |this, cx| {
            let path = worktree.path.clone();
            let in_the_way = cx
                .background_executor()
                .spawn(async move {
                    let target = manager.lock().sidebar_target(&path);
                    target.map_or(Ok(None), |it| it.work_not_agreed_to(changes, submodules))
                })
                .await;
            if let Some(error) = in_the_way.unwrap_or_else(Some) {
                let kept = Err(NotArchived::new(error, false));
                Self::finish_archive_worktree(this, worktree, kept, dialog, None, cx);
                return;
            }
            // Typed in while it was looked for changes.
            let unsaved = this.update(cx, |this, cx| {
                if this.has_unsaved_editors_in_worktree(&worktree.path, cx) {
                    return Some((worktree, dialog));
                }
                drop(this.remove_worktree_now(worktree, expected_branch, work, script, dialog, cx));
                None
            });
            if let Ok(Some((worktree, dialog))) = unsaved {
                let kept = Err(NotArchived::Failed {
                    error: VcsError::new(unsaved_editors_error(false)),
                    script_ran: false,
                });
                Self::finish_archive_worktree(this, worktree, kept, dialog, None, cx);
            }
        })
        .detach();
    }

    /// The end of [`Self::archive_worktree_now_checked`], except for "Keep this
    /// one". Tells how it ended, once that has been dealt with.
    fn remove_worktree_now(
        &mut self,
        worktree: Worktree,
        expected_branch: Option<BranchAt>,
        work: UnsavedWork,
        script: ArchiveScript,
        dialog: Option<(gpui_kit::WeakEntity<AppView>, u64)>,
        cx: &mut Context<Self>,
    ) -> ArchiveEnd {
        let (tell_end, end) = oneshot::channel();
        let Some(manager) = self.manager.clone() else {
            return end;
        };
        // Capture the linked issue BEFORE `forget_worktree`
        // clears `self.issue_links` in memory.
        let trackers = self.trackers.clone();
        let fallback_linked_issue = self.issue_links.get(&worktree.path).cloned();

        // Its terminals go first, so nothing is running inside the
        // directory while its script runs and it is removed.
        self.set_worktree_aside(&worktree.path, cx);
        cx.spawn(async move |this, cx| {
            let archived = {
                let worktree = worktree.clone();
                cx.background_executor()
                    .spawn(async move {
                        let (repo_id, archived, settings) = {
                            let mut manager = manager.lock();
                            let archived = manager.archive_worktree_deleting_branch(
                                &worktree.id,
                                expected_branch.as_ref(),
                                &work,
                                script,
                            )?;
                            let repo_id = tempest_core::worktree::stable_id(&worktree.repo_path);
                            (repo_id, archived, manager.repo_settings(&worktree.repo_path))
                        };
                        let linked = archived.removed_issue_link.clone().or(fallback_linked_issue);
                        let (ticket_warning, done_ticket) = tempest_linear::finish_issue(
                            &trackers,
                            &settings,
                            linked,
                            &worktree.name,
                        );
                        // Re-read the worktree list after the network call so
                        // worktrees added in the meantime are never overwritten by a
                        // pre-request snapshot.
                        let worktrees = manager.lock().worktrees(&repo_id);
                        Ok::<_, NotArchived>(ArchiveOutcome {
                            repo_id,
                            worktrees,
                            archived,
                            ticket_warning,
                            done_ticket,
                        })
                    })
                    .await
            };
            let ended = archived.as_ref().map(|_| ()).map_err(Clone::clone);
            Self::finish_archive_worktree(this, worktree, archived, dialog, None, cx);
            let _ = tell_end.send(ended);
        })
        .detach();
        cx.notify();
        end
    }

    fn finish_archive_worktree(
        this: gpui_kit::WeakEntity<Self>,
        worktree: Worktree,
        archived: Result<ArchiveOutcome, NotArchived>,
        dialog: Option<(gpui_kit::WeakEntity<AppView>, u64)>,
        keep_commit: Option<std::collections::HashMap<String, u64>>,
        cx: &mut gpui_kit::AsyncApp,
    ) {
        enum ArchiveFollowUp {
            Ok {
                affected: Vec<(gpui_kit::AnyWindowHandle, gpui_kit::WeakEntity<AppView>, bool)>,
                total_windows: usize,
                next_candidate: Option<String>,
                dialog_owner:
                    Option<(gpui_kit::AnyWindowHandle, gpui_kit::WeakEntity<AppView>, u64)>,
                warning: Option<String>,
            },
            Err {
                dialog_owner: Option<(gpui_kit::WeakEntity<AppView>, u64)>,
                reason: NotArchived,
            },
        }
        let follow_up = this
            .update(cx, |this, cx| {
                if keep_commit.is_some() {
                    this.unmark_keep_deleting(&worktree.path);
                }
                match archived {
                    Ok(ArchiveOutcome {
                        repo_id,
                        worktrees,
                        archived,
                        ticket_warning,
                        done_ticket,
                    }) => {
                        this.set_aside.remove(&worktree.path);
                        if let Some(at) = archived.unlinked_at {
                            this.issue_links.remove_as_of(&worktree.path, at);
                        }
                        if let Some(at) = archived.pr_checkout_unlinked_at {
                            this.pr_checkouts.remove_as_of(&worktree.path, at);
                        }
                        let (preserved_detached, preserved_any_dirty) =
                            if let Some(baseline_editor_epochs) = &keep_commit {
                                this.forget_worktree_preserving_dirty(
                                    &worktree.path,
                                    baseline_editor_epochs,
                                    cx,
                                )
                            } else {
                                // The rest went before its script ran (`release_worktree`).
                                this.forget_for_good(&worktree.path, cx);
                                (std::collections::HashSet::new(), false)
                            };
                        this.unbind_pr_watches_for_worktree(&worktree.path, cx);
                        this.worktrees.insert(repo_id, worktrees);
                        if this
                            .session
                            .as_mut()
                            .is_some_and(|session| session.remove_worktree_from_order(&worktree.path))
                        {
                            this.schedule_save(cx);
                        }
                        if let Some(ticket) = done_ticket {
                            this.clear_local_claim(&ticket);
                        }
                        // A freed slot may let automatic pickup claim the
                        // next available ticket right away.
                        this.trigger_linear_pickup_for_repo(&worktree.repo_path, false, cx);
                        let mut warnings: Vec<String> = [
                            archived.branch_delete_error,
                            archived.issue_link_error,
                            archived.leftover,
                            ticket_warning,
                        ]
                        .into_iter()
                        .flatten()
                        .collect();
                        if preserved_any_dirty {
                            warnings.push(format!(
                                "Worktree {} was deleted, but unsaved editor edits were preserved in an open window so you can copy or save them elsewhere.",
                                tempest_core::worktree::display_worktree_name(&worktree)
                            ));
                        }
                        let warning = (!warnings.is_empty()).then(|| warnings.join("\n"));

                        let affected: Vec<_> = this
                            .windows
                            .iter()
                            .filter(|w| {
                                w.worktree.as_deref() == Some(worktree.path.as_str())
                                    && !preserved_detached.contains(&w.id)
                            })
                            .map(|w| (w.handle, w.view.clone(), w.detached))
                            .collect();
                        let total_windows = this.windows.len();
                        // Only assign an unowned worktree so a surviving window never
                        // triggers `select_worktree`'s one-owner shortcut onto another
                        // window and leaves its own `WindowRecord` stale.
                        let next_candidate = this
                            .worktrees
                            .values()
                            .flatten()
                            .find(|ws| this.primary_window_for(&ws.path).is_none())
                            .map(|ws| ws.path.clone());
                        let dialog_owner = dialog.as_ref().and_then(|(view, dialog_id)| {
                            let handle = this
                                .windows
                                .iter()
                                .find(|w| w.view.entity_id() == view.entity_id())
                                .map(|w| w.handle)?;
                            Some((handle, view.clone(), *dialog_id))
                        });
                        if dialog.is_none()
                            && affected.iter().all(|(_, _, detached)| *detached)
                            && let Some(warn) = warning.clone()
                        {
                            this.show_notice(warn, cx);
                        }
                        cx.notify();
                        ArchiveFollowUp::Ok {
                            affected,
                            total_windows,
                            next_candidate,
                            dialog_owner,
                            warning,
                        }
                    }
                    Err(reason) => {
                        if dialog.is_none() {
                            this.put_worktree_back(&worktree.path, cx);
                            this.show_notice(kept_notice(&worktree, &reason), cx);
                        }
                        ArchiveFollowUp::Err { dialog_owner: dialog, reason }
                    }
                }
            })
            .ok();
        match follow_up {
            Some(ArchiveFollowUp::Ok {
                affected,
                total_windows,
                mut next_candidate,
                dialog_owner,
                warning,
            }) => {
                let dialog_id_for = |view: &gpui_kit::WeakEntity<AppView>| {
                    dialog_owner
                        .as_ref()
                        .filter(|(_, dv, _)| dv.entity_id() == view.entity_id())
                        .map(|(_, _, id)| *id)
                };
                let mut handled_dialog_owner = false;
                let mut remaining_windows = total_windows;
                for (handle, view, detached) in affected {
                    let dialog_id = dialog_id_for(&view);
                    if detached && dialog_id.is_none() && remaining_windows > 1 {
                        remaining_windows -= 1;
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    } else {
                        let next = next_candidate.take();
                        if dialog_id.is_some() {
                            handled_dialog_owner = true;
                        }
                        let warn = warning.clone();
                        let _ = handle.update(cx, |_, window, cx| {
                            let _ =
                                    view.update(cx, |app, cx| {
                                        let same_dialog = app
                                            .dialog
                                            .as_ref()
                                            .is_some_and(|state| Some(state.id) == dialog_id);
                                        let (next_keep_context, next_keep_queue) = if same_dialog {
                                            match app.dialog.take() {
                                                Some(DialogState {
                                                    dialog:
                                                        Dialog::Archive {
                                                            keep_context, keep_queue, ..
                                                        },
                                                    ..
                                                }) => (keep_context, keep_queue),
                                                _ => (None, Vec::new()),
                                            }
                                        } else {
                                            (None, Vec::new())
                                        };
                                        if app.detached {
                                            app.detached = false;
                                            let win_id = app.window_id.clone();
                                            app.core.update(cx, |core, _| {
                                                if let Some(w) = core.window_by_id_mut(&win_id) {
                                                    w.detached = false;
                                                    w.detached_tree = None;
                                                }
                                            });
                                        }
                                        app.selected = None;
                                        if let Some(next) = next {
                                            let managing = app.managing.take();
                                            let comparing = app.fan_out_view.take();
                                            app.select_worktree(&next, window, cx);
                                            app.managing = managing;
                                            app.fan_out_view = comparing;
                                        } else {
                                            app.sync_window_record(cx);
                                        }
                                        if let Some(warn) = warn {
                                            app.notice.set(warn);
                                        }
                                        if let Some(ctx) = next_keep_context
                                            && !next_keep_queue.is_empty()
                                        {
                                            app.advance_keep_queue(
                                                ctx,
                                                next_keep_queue,
                                                window,
                                                cx,
                                            );
                                        } else if same_dialog {
                                            app.focus_current_tab(window, cx);
                                        }
                                        cx.notify();
                                    });
                        });
                    }
                }
                if !handled_dialog_owner && let Some((handle, view, dialog_id)) = dialog_owner {
                    let warn = warning.clone();
                    let _ = handle.update(cx, |_, window, cx| {
                        let _ = view.update(cx, |app, cx| {
                            let same_dialog =
                                app.dialog.as_ref().is_some_and(|state| state.id == dialog_id);
                            let (next_keep_context, next_keep_queue) = if same_dialog {
                                match app.dialog.take() {
                                    Some(DialogState {
                                        dialog: Dialog::Archive { keep_context, keep_queue, .. },
                                        ..
                                    }) => (keep_context, keep_queue),
                                    _ => (None, Vec::new()),
                                }
                            } else {
                                (None, Vec::new())
                            };
                            if let Some(warn) = warn {
                                app.notice.set(warn);
                            }
                            if let Some(ctx) = next_keep_context
                                && !next_keep_queue.is_empty()
                            {
                                app.advance_keep_queue(ctx, next_keep_queue, window, cx);
                            } else if same_dialog {
                                app.focus_current_tab(window, cx);
                            }
                            cx.notify();
                        });
                    });
                }
            }
            Some(ArchiveFollowUp::Err { dialog_owner: Some((view, dialog_id)), reason }) => {
                let told = view.update(cx, |app, cx| {
                    let Some(state) = app.dialog.as_mut().filter(|state| state.id == dialog_id)
                    else {
                        app.notice.set(kept_notice(&worktree, &reason));
                        cx.notify();
                        return None;
                    };
                    if reason.script_ran()
                        && let Dialog::Archive { script, .. } = &mut state.dialog
                    {
                        // Once the script has succeeded, trying again goes on from there.
                        *script = ArchiveScript::Skip;
                    }
                    if let NotArchived::WouldLoseWork { why, .. } = &reason
                        && let Dialog::Archive {
                            dirty_warning, dirty_confirmed, deleting, uncommitted, submodules, ..
                        } = &mut state.dialog
                    {
                        let (removed, remove) = match *deleting {
                            true => ("deleted", "delete"),
                            false => ("archived", "archive"),
                        };
                        let (found, now) = match *why {
                            UNCOMMITTED_CHANGES => (
                                format!("Uncommitted changes appeared in this worktree before it was {removed}."),
                                "Worktree now has uncommitted changes".to_owned(),
                            ),
                            why => (
                                format!("This worktree was not {removed}: {why}."),
                                format!("Worktree was not {removed}"),
                            ),
                        };
                        // Confirming it counts for this, and for what was said before.
                        match *why {
                            SUBMODULE_COMMITS => *submodules = Some(true),
                            _ => *uncommitted = Some(true),
                        }
                        *dirty_warning = Some(format!(
                            "{found}{} Confirm below to discard them.",
                            reason.script_hint(),
                        ));
                        *dirty_confirmed = false;
                        state.busy = false;
                        state.error = Some(format!("{now}; confirm below to {remove}."));
                        cx.notify();
                        return Some(app.window_id.clone());
                    }
                    app.fail_dialog(kept_notice(&worktree, &reason), cx);
                    Some(app.window_id.clone())
                });
                // While the dialog asks, the worktree may yet be removed, so its
                // tabs wait for the answer (`keep_worktree_of_dialog`), or for
                // the window to be closed without one (`unregister_window`).
                let asked_in = told.ok().flatten();
                let _ = this.update(cx, |core, cx| {
                    match asked_in.filter(|id| core.windows.iter().any(|window| window.id == *id)) {
                        Some(window) => {
                            if let Some(aside) = core.set_aside.get_mut(&worktree.path) {
                                aside.asked_in = Some(window);
                            }
                        }
                        None => core.put_worktree_back(&worktree.path, cx),
                    }
                });
            }
            Some(ArchiveFollowUp::Err { dialog_owner: None, .. }) | None => {}
        }
    }

    /// Drop everything held for a worktree that is about to be removed. What
    /// it would miss if it is kept after all is held on to.
    pub(super) fn set_worktree_aside(&mut self, path: &str, cx: &mut Context<Self>) {
        let pr_monitor = self.pr_monitor.store.paused_monitor(path);
        let detached: Vec<_> = self
            .windows
            .iter()
            .filter(|window| window.detached && window.worktree.as_deref() == Some(path))
            .filter_map(|window| {
                Some((window.id.clone(), window.detached_tree.as_ref()?.to_state()))
            })
            .collect();
        self.release_worktree(path, cx);
        // Archived again after it was stopped, it has nothing left to drop.
        let aside = self.set_aside.entry(path.to_owned()).or_default();
        aside.asked_in = None;
        aside.pr_monitor = pr_monitor.or(aside.pr_monitor.take());
        aside.detached.extend(detached);
    }

    /// A worktree that was being archived is kept: the windows that show it
    /// get its tabs back, started afresh as after a restart of the app.
    pub(super) fn put_worktree_back(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(aside) = self.set_aside.remove(path) else {
            return;
        };
        if let Some(paused) = aside.pr_monitor {
            self.resume_pr_monitor(paused, cx);
        }
        for (window_id, tabs) in aside.detached {
            let is_empty = |window: &&mut super::core::WindowRecord| {
                window.detached
                    && window.detached_tree.is_none()
                    && window.worktree.as_deref() == Some(path)
            };
            if self.window_by_id_mut(&window_id).filter(is_empty).is_some() {
                let tree = self.hydrate_saved_tree(&tabs, path, false);
                if let Some(window) = self.window_by_id_mut(&window_id) {
                    window.detached_tree = Some(tree);
                }
            }
        }
        self.drop_closed_terminals(cx);
        self.sync_session_windows(cx);
        if self.primary_window_for(path).is_some() {
            self.ensure_worktree_tree(path, cx);
        }
        // What is not kept is read again: its ticket, its branch, and its pull
        // requests with the agents they belong to.
        self.refresh_worktrees(cx);
        self.refresh_sidebar_info(cx);
        self.nudge_branch_pr_discovery();
        cx.notify();
    }

    /// Drop everything held for a worktree while preserving any built-in editor
    /// buffers that became dirty or were modified/saved mid-commit (keeping those
    /// detached tabs open in their window, and opening a detached recovery window
    /// for any modified primary tabs so no edits are ever silently discarded).
    fn forget_worktree_preserving_dirty(
        &mut self,
        path: &str,
        baseline_editor_epochs: &std::collections::HashMap<String, u64>,
        cx: &mut Context<Self>,
    ) -> (std::collections::HashSet<String>, bool) {
        let mut preserved_detached = std::collections::HashSet::new();
        let mut dirty_primary_tabs = Vec::new();
        let mut preserved_any = false;
        let should_preserve = |editors: &std::collections::HashMap<
            String,
            Entity<crate::editor_view::EditorView>,
        >,
                               tab_id: &str,
                               cx: &gpui_kit::App|
         -> bool {
            editors.get(tab_id).is_some_and(|ed| {
                let ed = ed.read(cx);
                ed.is_dirty()
                    || match baseline_editor_epochs.get(tab_id) {
                        Some(base) => ed.change_epoch() != *base,
                        None => ed.change_epoch() > 0,
                    }
            })
        };

        if let Some(tree) = self.trees.remove(path) {
            for tab in tree.all_panes().into_iter().flat_map(|p| p.tabs.iter()) {
                if tab.kind == tempest_core::types::PaneTabKind::Browser {
                    self.browsers.remove(&tab.id);
                } else if should_preserve(&self.editors, &tab.id, cx) {
                    dirty_primary_tabs.push(tab.clone());
                }
            }
        }
        for win in &mut self.windows {
            if win.detached
                && win.worktree.as_deref() == Some(path)
                && let Some(tree) = win.detached_tree.take()
            {
                let mut dirty_tabs = Vec::new();
                for tab in tree.all_panes().into_iter().flat_map(|p| p.tabs.iter()) {
                    if tab.kind == tempest_core::types::PaneTabKind::Browser {
                        self.browsers.remove(&tab.id);
                    } else if should_preserve(&self.editors, &tab.id, cx) {
                        dirty_tabs.push(tab.clone());
                    }
                }
                if !dirty_tabs.is_empty() {
                    let selected = dirty_tabs.first().map(|t| t.id.clone());
                    let mut pane = tempest_core::pane::Pane::new(None);
                    pane.tabs = dirty_tabs;
                    pane.selected_tab_id = selected;
                    win.detached_tree = Some(tempest_core::pane::PaneNode::Leaf(pane));
                    preserved_detached.insert(win.id.clone());
                    preserved_any = true;
                }
            }
        }
        if !dirty_primary_tabs.is_empty() {
            preserved_any = true;
            let selected = dirty_primary_tabs.first().map(|t| t.id.clone());
            let mut pane = tempest_core::pane::Pane::new(None);
            pane.tabs = dirty_primary_tabs;
            pane.selected_tab_id = selected;
            let recovery_tree = tempest_core::pane::PaneNode::Leaf(pane);
            let init =
                super::core::WindowInit::detached_with(path.to_owned(), recovery_tree.clone());
            self.pending_detached_trees.insert(
                init.id.clone(),
                super::core::PendingDetachedMove {
                    source_window_id: String::new(),
                    source_pane_id: String::new(),
                    worktree: path.to_owned(),
                    tree: recovery_tree,
                },
            );
            self.open_new_window(init, None, cx);
        }
        self.forget_run_pane(path, cx);
        self.on_worktree_forgotten_forwards(path, cx);
        self.stop_pr_monitor(path, cx);
        self.forget_pr_worktree_state(path);
        self.sidebar_info.remove(path);
        if self.moved_worktrees.remove(path) {
            self.save_moved_worktrees(cx);
        }
        self.browser_tokens.retain(|_, grant| grant.worktree != path);
        self.trusted_terminal_worktrees.retain(|_, wt| wt != path);
        self.worktree_canon_cache.remove(path);
        self.worktree_guard_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_canon_root(path);
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let owned = path.to_owned();
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |app, _| {
                    app.focused_panes.remove(&owned);
                    app.maximized_panes.remove(&owned);
                });
            }
        });
        // Views for this worktree have been dropped above, so identifier removal is safe.
        self.delete_agent_logins(path);
        self.drop_closed_terminals(cx);
        (preserved_detached, preserved_any)
    }

    /// Drop everything held for a worktree, ending its terminals.
    pub(super) fn forget_worktree(&mut self, path: &str, cx: &mut Context<Self>) {
        self.release_worktree(path, cx);
        self.forget_for_good(path, cx);
    }

    /// The rest of [`Self::forget_worktree`] after `release_worktree`, once the
    /// worktree is gone: what it could not be given back, or not after the app
    /// had been quit while a dialog asked about it.
    pub(super) fn forget_for_good(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.moved_worktrees.remove(path) {
            self.save_moved_worktrees(cx);
        }
        self.stop_pr_monitor(path, cx);
        // Views for this worktree have been dropped, so identifier removal is safe.
        self.delete_agent_logins(path);
    }

    /// Delete the website data of a worktree's agent browser. Only once nothing
    /// shows a page of it, and the worktree is gone: it cannot be given back.
    fn delete_agent_logins(&mut self, path: &str) {
        #[cfg(test)]
        self.logins_deleted.push(path.to_owned());
        crate::browser_view::clear_worktree_agent_logins(path, true, |_| {});
    }

    /// [`Self::forget_worktree`] for one that may yet be kept: what it could
    /// not get back is left alone (`forget_for_good`).
    fn release_worktree(&mut self, path: &str, cx: &mut Context<Self>) {
        self.replace_undos.remove(path);
        if let Some(tree) = self.trees.remove(path) {
            for tab in tree.all_panes().into_iter().flat_map(|p| p.tabs.iter()) {
                if tab.kind == tempest_core::types::PaneTabKind::Browser {
                    self.browsers.remove(&tab.id);
                }
            }
        }
        for win in &mut self.windows {
            if win.detached
                && win.worktree.as_deref() == Some(path)
                && let Some(tree) = win.detached_tree.take()
            {
                for tab in tree.all_panes().into_iter().flat_map(|p| p.tabs.iter()) {
                    if tab.kind == tempest_core::types::PaneTabKind::Browser {
                        self.browsers.remove(&tab.id);
                    }
                }
            }
        }
        self.forget_run_pane(path, cx);
        self.on_worktree_forgotten_forwards(path, cx);
        self.pause_pr_monitor(path, cx);
        self.forget_pr_worktree_state(path);
        self.sidebar_info.remove(path);
        self.issue_links.remove(path);
        self.pr_checkouts.remove(path);
        self.browser_tokens.retain(|_, grant| grant.worktree != path);
        self.trusted_terminal_worktrees.retain(|_, wt| wt != path);
        self.worktree_canon_cache.remove(path);
        self.worktree_guard_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_canon_root(path);
        let views: Vec<_> = self.windows.iter().map(|w| w.view.clone()).collect();
        let owned = path.to_owned();
        cx.defer(move |cx| {
            for view in views {
                let _ = view.update(cx, |app, _| {
                    app.focused_panes.remove(&owned);
                    app.maximized_panes.remove(&owned);
                });
            }
        });
        self.drop_closed_terminals(cx);
    }
}

impl AppView {
    /// On the first run (no config file yet), ask where worktrees go and
    /// say which tools were found.
    pub(super) fn offer_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (config, config_file) = {
            let core = self.core.read(cx);
            (core.config.clone(), core.paths.config_file())
        };
        cx.spawn_in(window, async move |this, cx| {
            let programs = cx
                .background_executor()
                .spawn(async move {
                    if config_file.exists() {
                        return None;
                    }
                    let resolver = tempest_core::config::PathResolver::default();
                    let found = |name: &str, configured: &Option<String>| {
                        resolver.resolve(name, configured.as_deref()).is_ok()
                    };
                    Some(vec![
                        ("git", found("git", &config.git_path), false),
                        ("jj", found("jj", &config.jj_path), true),
                        ("claude", found("claude", &config.claude_path), false),
                        ("codex", found("codex", &config.codex_path), true),
                        ("agy", found("agy", &config.antigravity_path), true),
                        ("vibe", found("vibe", &config.vibe_path), true),
                        ("gh", found("gh", &config.gh_path), true),
                    ])
                })
                .await;
            let Some(programs) = programs else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let default = this.core.read(cx).config.worktree_root.clone();
                let root = cx.new(|cx| InputState::new(window, cx).default_value(default));
                this.open_dialog(Dialog::Onboarding { root, programs }, window, cx);
            });
        })
        .detach();
    }
}

// --- Clone Repository and New GitHub Repository ---

fn clone_label(text: &'static str) -> Div {
    div().text_size(px(11.)).text_color(theme::subtext()).child(text)
}

fn clone_note(text: impl Into<SharedString>) -> Div {
    div().text_size(px(11.)).text_color(theme::overlay()).child(text.into())
}

fn clone_field(input: &Entity<InputState>, disabled: bool) -> Div {
    div()
        .rounded_md()
        .border_1()
        .border_color(theme::surface1())
        .child(Input::new(input).appearance(false).disabled(disabled))
}

impl AppView {
    /// Ask for a repository to clone.
    pub(super) fn open_clone_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("~/tempest/repos/…"));
        let to = CloneTo { path, with_jj: false, colocate: false };
        self.open_clone_dialog(String::new(), to, window, cx);
    }

    fn open_clone_dialog(
        &mut self,
        address: String,
        to: CloneTo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("owner/repository, or any Git address")
                .default_value(address)
        });
        let repos = GithubRepoPicker::default();
        self.open_dialog(Dialog::Clone { url, repos, to }, window, cx);
        let Some(dialog_id) = self.dialog.as_ref().map(|state| state.id) else {
            return;
        };
        let tools = self.core.read(cx).pr_tools();
        cx.spawn(async move |this, cx| {
            let listed = cx
                .background_executor()
                .spawn(async move { repo_sources::list_github_repos(&tools) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(DialogState { id, dialog: Dialog::Clone { repos, .. }, .. }) =
                    &mut this.dialog
                    && *id == dialog_id
                {
                    repos.listed = Some(listed);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Ask for a repository to make on GitHub.
    pub(super) fn open_create_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| {
            InputState::new(window, cx).placeholder("my-project, or organization/my-project")
        });
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("~/tempest/repos/…"));
        let to = CloneTo { path, with_jj: false, colocate: false };
        // Private until the user says otherwise: that can be undone.
        self.open_dialog(Dialog::CreateRepo { name, private: true, to }, window, cx);
    }

    /// Clone what the open dialog asks for, made on GitHub first if it is
    /// new, and go to it.
    fn submit_clone(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let core = self.core.read(cx);
        let (Some(manager), tools) = (core.manager.clone(), core.pr_tools()) else {
            return;
        };
        let Some(state) = self.dialog.as_mut().filter(|state| !state.busy) else {
            return;
        };
        let typed = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        let (source, to) = match &state.dialog {
            Dialog::Clone { url, to, .. } => (repo_sources::Source::Existing(typed(url)), to),
            Dialog::CreateRepo { name, private, to } => {
                (repo_sources::Source::New { name: typed(name), private: *private }, to)
            }
            _ => return,
        };
        let request = CloneRequest {
            source,
            path: typed(&to.path),
            vcs: if to.with_jj { VcsType::Jj } else { VcsType::Git },
            colocate: to.colocate,
        };
        if let Err(error) = request.folder() {
            return self.fail_dialog(error, cx);
        }
        let dialog_id = state.id;
        state.busy = true;
        state.error = None;
        cx.notify();
        let core = self.core.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            let (request, added) = cx
                .background_executor()
                .spawn(async move {
                    // The app's tests do not wait for GitHub to catch up.
                    let pauses: &[_] =
                        if cfg!(test) { &[] } else { &repo_sources::NEW_REPO_PAUSES };
                    let added = request.run(&tools, pauses).map(|clone| {
                        let mut manager = manager.lock();
                        let repo = manager
                            .add_repo(&clone.path.to_string_lossy())
                            .map_err(|error| clone.not_added(&error.0))?;
                        let worktrees = manager.worktrees(&repo.id);
                        let settings = manager.repo_settings(&repo.path);
                        Ok::<_, String>((repo, worktrees, settings))
                    });
                    (request, added)
                })
                .await;
            // Listed first, and in every window: the one that asked may have
            // been closed.
            let added = added.map(|added| {
                added.map(|(repo, worktrees, settings)| {
                    let first = worktrees.first().map(|worktree| worktree.path.clone());
                    let name = repo.name.clone();
                    let _ = core.update(cx, |core, cx| {
                        core.show_added_repo(repo, worktrees, settings, cx);
                    });
                    (name, first)
                })
            });
            let told = this
                .update_in(cx, |this, window, cx| {
                    // Put away meanwhile, the dialog no longer says how it
                    // went, and what is in front is left there.
                    if this.dialog.as_ref().is_none_or(|state| state.id != dialog_id) {
                        return false;
                    }
                    match &added {
                        Ok(added) => {
                            this.close_dialog(window, cx);
                            if let Ok((_, Some(path))) = added {
                                this.select_worktree(path, window, cx);
                            }
                            // A clone that is there but not listed is told of
                            // in a notice: trying again would make another.
                            added.is_ok()
                        }
                        Err(error) => {
                            // It must not be made twice: what is left to do
                            // is to clone it.
                            if let Some(created) = &error.created {
                                let to = this.clone_to(&request, window, cx);
                                // A name alone is no address: git would look
                                // for a folder called that on this Mac.
                                let address =
                                    if created.contains('/') { created.as_str() } else { "" };
                                this.open_clone_dialog(address.to_owned(), to, window, cx);
                            }
                            this.fail_dialog(error.to_string(), cx);
                            true
                        }
                    }
                })
                .unwrap_or(false);
            if !told {
                let _ = core.update(cx, |core, cx| {
                    core.notice.set(match added {
                        Ok(Ok((name, _))) => format!("Added {name}"),
                        Ok(Err(message)) => message,
                        Err(error) => error.to_string(),
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The fields for where a clone goes, as `request` has them.
    fn clone_to(
        &self,
        request: &CloneRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> CloneTo {
        let path = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("~/tempest/repos/…")
                .default_value(request.path.clone())
        });
        CloneTo { path, with_jj: request.vcs == VcsType::Jj, colocate: request.colocate }
    }

    /// Have ↑ and ↓ be at none of the repositories: another was typed or
    /// clicked, and Return is for that one.
    fn leave_github_repos(&mut self, cx: &mut Context<Self>) {
        if let Some(DialogState { dialog: Dialog::Clone { repos, .. }, .. }) = &mut self.dialog {
            repos.at = None;
        }
        cx.notify();
    }

    /// ↑ and ↓ in Clone Repository's first field go along the repositories
    /// under it, and Return there takes the one they are at. `false` when the
    /// key is not for them.
    fn github_repo_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(DialogState { busy: false, dialog: Dialog::Clone { url, repos, .. }, .. }) =
            &mut self.dialog
        else {
            return false;
        };
        if !url.read(cx).focus_handle(cx).is_focused(window) {
            return false;
        }
        let typed = url.read(cx).value().trim().to_owned();
        let shown: Vec<String> =
            repos.shown(&typed).into_iter().map(|repo| repo.slug.clone()).collect();
        let at = shown.iter().position(|slug| Some(slug) == repos.at.as_ref());
        let next = match (key, at) {
            ("down", None) => Some(0),
            ("down", Some(at)) => Some((at + 1).min(shown.len() - 1)),
            ("up", at) => at.and_then(|at| at.checked_sub(1)),
            // Taken already, Return clones it.
            ("enter", Some(at)) if shown[at] != typed => {
                let slug = shown[at].clone();
                url.update(cx, |input, cx| input.set_value(slug, window, cx));
                repos.at = None;
                cx.notify();
                return true;
            }
            _ => return false,
        };
        repos.at = next.and_then(|at| shown.get(at).cloned());
        if let Some(at) = next {
            repos.scroll.scroll_to_item(at);
        }
        cx.notify();
        true
    }

    /// The body of Clone Repository.
    fn render_clone_repo(
        &self,
        url: &Entity<InputState>,
        repos: &GithubRepoPicker,
        to: &CloneTo,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id("clone-repo-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .child(clone_label("Repository"))
            .child(clone_field(url, busy))
            .child(clone_label("Yours on GitHub"))
            .child(self.render_github_repos(url, repos, busy, cx))
            .child(self.render_clone_to(to, busy, cx))
            .into_any_element()
    }

    fn render_github_repos(
        &self,
        url: &Entity<InputState>,
        repos: &GithubRepoPicker,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let listed = match &repos.listed {
            None => return clone_note("Loading…").into_any_element(),
            Some(Err(error)) => return clone_note(error.clone()).into_any_element(),
            Some(Ok(listed)) => listed,
        };
        let typed = url.read(cx).value().trim().to_owned();
        let shown = repos.shown(&typed);
        if shown.is_empty() {
            return clone_note(if listed.is_empty() {
                "You have none there yet."
            } else {
                "None of those pushed to lately match. Any other can still be cloned by its name or address."
            })
            .into_any_element();
        }
        let mut list = div()
            .id("clone-github-repos")
            .debug_selector(|| "clone-github-repos".to_owned())
            .max_h(px(180.))
            .flex_none()
            .overflow_y_scroll()
            .track_scroll(&repos.scroll)
            .rounded_md()
            .border_1()
            .border_color(theme::surface1())
            .bg(theme::mantle())
            .p_1()
            .flex()
            .flex_col()
            .gap_0p5();
        for repo in shown {
            let id = format!("clone-github-repo-{}", repo.slug);
            let (url, slug) = (url.clone(), repo.slug.clone());
            list = list.child(
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(move || id.clone())
                    .flex_none()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .when(repo.slug == typed || repos.at.as_ref() == Some(&repo.slug), |row| {
                        row.bg(theme::surface1())
                    })
                    .when(!busy, |row| {
                        row.cursor_pointer().hover(|style| style.bg(theme::surface0())).on_click(
                            cx.listener(move |this, _, window, cx| {
                                url.update(cx, |input, cx| {
                                    input.set_value(slug.clone(), window, cx);
                                    input.focus(window, cx);
                                });
                                this.leave_github_repos(cx);
                            }),
                        )
                    })
                    .child(div().flex_none().text_color(theme::blue()).child(repo.slug.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(theme::subtext())
                            .child(repo.description.clone()),
                    )
                    .when(repo.private, |row| row.child(clone_note("Private").flex_none())),
            );
        }
        list.into_any_element()
    }

    /// The body of New GitHub Repository.
    fn render_create_repo(
        &self,
        name: &Entity<InputState>,
        private: bool,
        to: &CloneTo,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let choice = |id: &'static str, text: &'static str, is: bool, cx: &mut Context<Self>| {
            let button = Button::new(id)
                .debug_selector(move || id.to_owned())
                .xsmall()
                .disabled(busy)
                .label(text)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(DialogState {
                        busy: false,
                        dialog: Dialog::CreateRepo { private, .. },
                        ..
                    }) = &mut this.dialog
                    {
                        *private = is;
                        cx.notify();
                    }
                }));
            if private == is { button.primary() } else { button.outline() }
        };
        div()
            .id("create-repo-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .child(clone_label("Name"))
            .child(clone_field(name, busy))
            .child(clone_label("Who can see it"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(choice("create-repo-private", "Private", true, cx))
                    .child(choice("create-repo-public", "Public", false, cx))
                    .child(clone_note(if private {
                        "Only you, and those given access on GitHub"
                    } else {
                        "Anyone on the internet"
                    })),
            )
            .child(self.render_clone_to(to, busy, cx))
            .child(clone_note(
                "It starts with a README, so that worktrees have a commit to start from.",
            ))
            .into_any_element()
    }

    /// Where the clone goes and with which tool, in both dialogs.
    fn render_clone_to(&self, to: &CloneTo, busy: bool, cx: &mut Context<Self>) -> Div {
        let toggle = |id: &'static str,
                      text: &'static str,
                      on: bool,
                      cx: &mut Context<Self>,
                      set: fn(&mut CloneTo, bool)| {
            Checkbox::new(id)
                .debug_selector(move || id.to_owned())
                .small()
                .checked(on)
                .disabled(busy)
                .label(text)
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    if let Some(DialogState {
                        busy: false,
                        dialog: Dialog::Clone { to, .. } | Dialog::CreateRepo { to, .. },
                        ..
                    }) = &mut this.dialog
                    {
                        set(to, *checked);
                        cx.notify();
                    }
                }))
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(clone_label("Where to put it (empty: ~/tempest/repos/<its name>)"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(clone_field(&to.path, busy)))
                    .child(
                        Button::new("clone-browse")
                            .outline()
                            .small()
                            .disabled(busy)
                            .label("Browse…")
                            .on_click(cx.listener({
                                let path = to.path.clone();
                                move |this, _, window, cx| {
                                    this.browse_for_folder(path.clone(), window, cx)
                                }
                            })),
                    ),
            )
            .child(toggle("clone-with-jj", "Clone with Jujutsu", to.with_jj, cx, |to, on| {
                to.with_jj = on
            }))
            .when(to.with_jj, |body| {
                body.child(toggle(
                    "clone-colocate",
                    "Keep a .git beside it (colocate)",
                    to.colocate,
                    cx,
                    |to, on| to.colocate = on,
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{
        Scratch, add_second_worktree, app_on_repo, app_on_repo_in_root, edit_unsaved, eventually,
        git, set_archive_script,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use super::*;
    use gpui_kit::{
        KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext,
    };
    use tempest_core::types::PaneTabKind;

    #[test]
    fn branches_are_suggested_by_what_was_typed() {
        let branches: Vec<String> =
            ["main", "feature/login", "Fix/main-menu", "release"].map(str::to_owned).into();
        assert_eq!(
            matching_branches(branches.iter().map(String::as_str), "MAIN"),
            ["main", "Fix/main-menu"]
        );
        assert_eq!(
            matching_branches(branches.iter().map(String::as_str), " f"),
            ["feature/login", "Fix/main-menu"]
        );
        assert_eq!(matching_branches(branches.iter().map(String::as_str), "").len(), 4);
        assert!(matching_branches(branches.iter().map(String::as_str), "nothing").is_empty());
    }

    #[gpui_kit::test]
    fn files_opened_lately_are_offered_once_closed(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let notes = format!("{}/notes.txt", scratch.worktree);
        std::fs::write(scratch.repo.join("other.txt"), "other\n").unwrap();
        let other = format!("{}/other.txt", scratch.worktree);
        for file in [&notes, &other] {
            view.update_in(cx, |app, window, cx| app.open_file(file, None, None, window, cx));
            cx.run_until_parked();
        }
        let offered = |cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| {
                app.run_command("palette.recent-files", window, cx)
            });
            let listed = view.read_with(cx, |app, _| {
                app.palette.as_ref().unwrap().files.as_ref().unwrap().files.to_vec()
            });
            view.update_in(cx, |app, window, cx| app.run_command("palette.toggle", window, cx));
            listed
        };
        // Both are open, so neither is offered.
        assert!(offered(cx).is_empty());

        // Close the first; it is offered, and Enter opens it again.
        let (pane, tab) = view.read_with(cx, |app, cx| {
            let pane = app.current_pane(cx).unwrap();
            let tab = pane.tabs.iter().find(|tab| tab.editor_file_path.as_deref() == Some(&notes));
            (pane.id.clone(), tab.unwrap().id.clone())
        });
        view.update_in(cx, |app, window, cx| app.close_tab_now(&pane, &tab, window, cx));
        cx.run_until_parked();
        assert_eq!(offered(cx), std::slice::from_ref(&notes));
        view.update_in(cx, |app, window, cx| app.run_command("palette.recent-files", window, cx));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let tab = app.current_pane(cx).and_then(|pane| pane.selected_tab()).unwrap();
            assert_eq!(tab.editor_file_path.as_deref(), Some(notes.as_str()));
        });
    }

    #[gpui_kit::test]
    fn the_toolbar_opens_tabs_and_panes(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let panes = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let (_, tree) = app.current_tree(cx).unwrap();
                tree.all_panes()
                    .iter()
                    .map(|pane| pane.tabs.iter().map(|tab| tab.kind).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(panes(cx), [[PaneTabKind::Shell]]);
        // New: a tab in the pane in front. Split: a pane beside it.
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::HistoryViewer, false, false, window, cx)
        });
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::KeymapHelp, false, true, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            panes(cx),
            [vec![PaneTabKind::Shell, PaneTabKind::HistoryViewer], vec![PaneTabKind::KeymapHelp]]
        );
        // The frame draws with every part of it showing.
        view.update_in(cx, |app, window, cx| {
            app.run_command("run-pane.toggle", window, cx);
            app.run_command("session-panel.toggle", window, cx);
            app.run_command("sidebar.files", window, cx);
        });
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| app.run_command("sidebar.attention", window, cx));
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn the_edges_of_the_side_panels_and_the_run_pane_drag(cx: &mut TestAppContext) {
        use gpui_kit::{Modifiers, MouseButton, point};
        let (scratch, view, cx) = app_on_repo(cx);
        let drag = |from: gpui_kit::Point<gpui_kit::Pixels>,
                    to: gpui_kit::Point<gpui_kit::Pixels>,
                    cx: &mut gpui_kit::VisualTestContext| {
            cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
            cx.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::default());
            cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
            cx.run_until_parked();
        };
        // The sidebar's edge is past the activity bar and the sidebar.
        let edge = view.read_with(cx, |app, _| px(44.) + px(app.sidebar_width));
        drag(point(edge, px(300.)), point(edge + px(60.), px(300.)), cx);
        view.read_with(cx, |app, _| {
            assert_eq!(app.sidebar_width, 320.);
            assert!(app.edge_drag.is_none());
        });
        // It stops at its narrowest.
        drag(point(edge + px(60.), px(300.)), point(px(10.), px(300.)), cx);
        view.read_with(cx, |app, _| assert_eq!(app.sidebar_width, 180.));

        // The session panel's edge: dragging left widens it.
        view.update_in(cx, |app, window, cx| app.run_command("session-panel.toggle", window, cx));
        cx.run_until_parked();
        let (width, height) = cx.update(|window, _| {
            let size = window.viewport_size();
            (size.width, size.height)
        });
        let edge = view.read_with(cx, |app, _| width - px(app.session_panel_width));
        drag(point(edge, px(300.)), point(edge - px(40.), px(300.)), cx);
        view.read_with(cx, |app, _| assert_eq!(app.session_panel_width, 340.));

        // The Run pane's top edge: dragging up makes it taller.
        let worktree = scratch.worktree.clone();
        view.update_in(cx, |app, window, cx| app.run_command("run-pane.toggle", window, cx));
        cx.run_until_parked();
        let before = view.read_with(cx, |app, cx| app.core.read(cx).run_pane_height(&worktree));
        // Above the status bar by the pane's height.
        let top = height - px(34.) - px(before);
        drag(point(px(600.), top + px(1.)), point(px(600.), top - px(49.)), cx);
        view.read_with(cx, |app, cx| {
            assert_eq!(app.core.read(cx).run_pane_height(&worktree), before + 50.)
        });
    }

    #[gpui_kit::test]
    fn a_row_of_the_palette_can_be_clicked(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("palette.toggle", window, cx));
        cx.simulate_input("keyboard shortcuts");
        cx.run_until_parked();
        // The first row, under the palette's input.
        let width = cx.update(|window, _| window.viewport_size().width);
        cx.simulate_click(gpui_kit::point(width / 2., px(160.)), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.palette.is_none());
            let tab = app.current_pane(cx).and_then(|pane| pane.selected_tab()).unwrap();
            assert_eq!(tab.kind, PaneTabKind::KeymapHelp);
        });
    }

    #[gpui_kit::test]
    fn a_missing_claude_settings_file_is_made_when_agreed_to(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let file = std::path::PathBuf::from(&scratch.worktree).join(".claude/settings.json");
        let ask = |cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| {
                app.run_command("open-workspace-claude-settings", window, cx)
            });
            eventually(cx, "the question is asked", |cx| cx.has_pending_prompt());
        };
        // Declined, nothing is made.
        ask(cx);
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(!file.exists());
        // Agreed to, it is made and opened.
        ask(cx);
        cx.simulate_prompt_answer("Create");
        let path = file.to_string_lossy().into_owned();
        eventually(cx, "the file is open", |cx| {
            view.read_with(cx, |app, cx| {
                app.current_pane(cx)
                    .and_then(|pane| pane.selected_tab())
                    .is_some_and(|tab| tab.editor_file_path.as_deref() == Some(path.as_str()))
            })
        });
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{}\n");
    }

    #[gpui_kit::test]
    fn a_command_opens_its_tab_in_a_pane_to_the_side(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        view.update_in(cx, |app, window, cx| app.run_command("palette.toggle", window, cx));
        cx.simulate_input("keyboard shortcuts");
        cx.run_until_parked();
        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.palette.is_none());
            let (_, tree) = app.current_tree(cx).unwrap();
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 2);
            // The new pane is on the right, with the shortcuts in it.
            assert_eq!(panes[1].selected_tab().unwrap().kind, PaneTabKind::KeymapHelp);
            assert_eq!(panes[0].tabs.len(), 1);
        });
    }

    #[gpui_kit::test]
    fn go_to_file_opens_the_best_match_for_the_query_as_typed(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::create_dir_all(scratch.repo.join("deep/targeted")).unwrap();
        std::fs::write(scratch.repo.join("deep/targeted/x.txt"), "far\n").unwrap();
        std::fs::write(scratch.repo.join("target.txt"), "near\n").unwrap();
        std::fs::write(scratch.repo.join("other.txt"), "no\n").unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("open-with-monaco", window, cx));
        eventually(cx, "the files are listed", |cx| {
            view.read_with(cx, |app, _| {
                app.palette
                    .as_ref()
                    .and_then(|palette| palette.files.as_ref())
                    .is_some_and(|list| !list.loading)
            })
        });
        // The list shown is what matched, and is kept for the query.
        cx.simulate_input("targ");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let palette = app.palette.as_ref().unwrap();
            let shown: Vec<&str> =
                palette.file_matches().iter().map(|found| found.file.as_str()).collect();
            assert_eq!(shown, ["target.txt", "deep/targeted/x.txt"]);
            assert!(palette.file_matches_wanted(cx).is_none());
        });
        // Typed and chosen at once: the choice is among the matches of
        // all that was typed, not of what had been found when Enter came.
        // Enter asked for one query is not done for another typed after it.
        view.update_in(cx, |app, window, cx| {
            let input = app.palette.as_ref().unwrap().input.clone();
            input.update(cx, |input, cx| input.set_value("other", window, cx));
            app.run_palette_selection(window, cx);
            input.update(cx, |input, cx| input.set_value("targ", window, cx));
        });
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            let palette = app.palette.as_ref().expect("still open: that Enter was dropped");
            assert_eq!(palette.pending, None);
        });
        view.update_in(cx, |app, window, cx| {
            // On the second row of the two, before the query narrows to one.
            app.palette.as_mut().unwrap().selected = 1;
            let input = app.palette.as_ref().unwrap().input.clone();
            input.update(cx, |input, cx| input.set_value("targed/x", window, cx));
            assert!(app.palette.as_ref().unwrap().file_matches_wanted(cx).is_some());
            app.run_palette_selection(window, cx);
            assert!(app.palette.is_some(), "waits for the matches");
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.palette.is_none());
            let tab = app.current_pane(cx).unwrap().selected_tab().unwrap().clone();
            assert!(
                tab.editor_file_path
                    .as_deref()
                    .is_some_and(|p| p.ends_with("/deep/targeted/x.txt")),
                "{:?}",
                tab.editor_file_path
            );
        });
    }

    #[gpui_kit::test]
    fn a_file_is_opened_in_a_pane_to_the_side(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("beside.txt"), "text\n").unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("open-with-monaco", window, cx));
        eventually(cx, "the files are listed", |cx| {
            view.read_with(cx, |app, _| {
                app.palette
                    .as_ref()
                    .and_then(|palette| palette.files.as_ref())
                    .is_some_and(|list| !list.loading)
            })
        });
        cx.simulate_input("beside");
        cx.run_until_parked();
        cx.simulate_keystrokes("right");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            assert!(app.palette.is_none());
            let (_, tree) = app.current_tree(cx).unwrap();
            let panes = tree.all_panes();
            assert_eq!(panes.len(), 2);
            // The first pane is as it was; the file is in the new one, in front.
            assert_eq!(panes[0].tabs.len(), 1);
            let tab = panes[1].selected_tab().unwrap();
            assert!(tab.editor_file_path.as_deref().is_some_and(|p| p.ends_with("/beside.txt")));
            assert_eq!(app.current_pane(cx).unwrap().id, panes[1].id);
        });
    }

    #[gpui_kit::test]
    fn manage_scripts_and_repository_settings_show_separate_things(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        view.update_in(cx, |app, window, cx| app.open_manage_scripts(repo.clone(), window, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("repo-script-add-new").is_some());
        assert!(cx.debug_bounds("repo-worktree-include").is_none());
        view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));

        view.update_in(cx, |app, window, cx| app.open_repo_settings(repo.clone(), window, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("repo-worktree-include").is_some());
        assert!(cx.debug_bounds("repo-script-add-new").is_none());
    }

    #[gpui_kit::test]
    fn a_repositorys_settings_decide_which_scripts_are_offered(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        std::fs::write(scratch.repo.join("package.json"), r#"{"scripts":{"dev":"echo dev"}}"#)
            .unwrap();
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let offered = |cx: &mut gpui_kit::VisualTestContext| {
            view.update_in(cx, |app, window, cx| app.run_command("run-script", window, cx));
            eventually(cx, "the scripts are listed", |cx| {
                view.read_with(cx, |app, _| {
                    app.palette
                        .as_ref()
                        .and_then(|palette| palette.files.as_ref())
                        .is_some_and(|list| !list.loading)
                })
            });
            let listed = view.read_with(cx, |app, _| {
                app.palette.as_ref().unwrap().files.as_ref().unwrap().files.to_vec()
            });
            view.update_in(cx, |app, window, cx| app.run_command("palette.toggle", window, cx));
            listed
        };
        assert_eq!(offered(cx), ["package.json/dev"]);

        // Repository Settings sets the prepare script...
        view.update_in(cx, |app, window, cx| {
            app.open_repo_settings(repo.clone(), window, cx);
            let Some(DialogState { dialog: Dialog::RepoSettings { prepare, .. }, .. }) =
                &mut app.dialog
            else {
                panic!("the dialog is not open");
            };
            prepare.update(cx, |input, cx| input.set_value("make deps", window, cx));
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the prepare script is saved", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });

        // ...and Manage Scripts adds a script and turns package.json's off,
        // keeping the prepare script.
        view.update_in(cx, |app, window, cx| {
            app.open_manage_scripts(repo.clone(), window, cx);
            app.open_new_custom_script(window, cx);
        });
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { draft, script_editor: Some(editor), .. },
                ..
            }) = &mut app.dialog
            else {
                panic!("the dialog is not open");
            };
            draft.disable_package_scripts = Some(true);
            editor.name.update(cx, |input, cx| input.set_value("greet", window, cx));
            editor.command.clone().update(cx, |input, cx| input.set_value("", window, cx));
        });
        // A name without a command is refused.
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        view.read_with(cx, |app, _| assert!(app.dialog.as_ref().unwrap().error.is_some()));
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            {
                editor
                    .command
                    .clone()
                    .update(cx, |input, cx| input.set_value("echo hi", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the settings are saved", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        let saved = std::fs::read_to_string(scratch.config.join("repo-settings.json")).unwrap();
        assert!(saved.contains("make deps") && saved.contains("echo hi"), "{saved}");
        assert_eq!(offered(cx), ["Custom/greet"]);

        // The script can be taken away again.
        view.update_in(cx, |app, window, cx| app.open_manage_scripts(repo.clone(), window, cx));
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::RepoSettings { draft, .. }, .. }) =
                &mut app.dialog
            {
                assert_eq!(draft.prepare_script, "make deps");
                draft.custom_scripts = Some(Vec::new());
                draft.disable_package_scripts = Some(false);
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the settings are saved again", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert_eq!(offered(cx), ["package.json/dev"]);
    }

    #[gpui_kit::test]
    fn a_script_can_be_kept_in_a_file_and_edited_in_a_tab(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        // One as tempest2 writes it: a file in the worktree, by a relative path.
        let from_tempest2: RepoSettings = serde_json::from_value(serde_json::json!({
            "prepareScript": "", "archiveScript": "",
            "customScripts": [{ "id": "a", "name": "deploy", "script": "", "scriptPath": "scripts/deploy.sh" }],
        }))
        .unwrap();
        view.update(cx, |app, cx| {
            app.core
                .update(cx, |core, _| core.repo_settings.insert(repo.path.clone(), from_tempest2))
        });
        std::fs::create_dir_all(scratch.repo.join("scripts")).unwrap();
        std::fs::write(scratch.repo.join("scripts/deploy.sh"), "echo deploying\n").unwrap();

        // Add another, kept in a file that is not there yet.
        let lint = scratch.config.join("lint.sh");
        view.update_in(cx, |app, window, cx| app.open_manage_scripts(repo.clone(), window, cx));
        cx.run_until_parked();
        let add =
            cx.debug_bounds("repo-script-add-new").expect("add script button is drawn").center();
        cx.simulate_click(add, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        let choose = cx.debug_bounds("repo-script-file").expect("the kinds are drawn").center();
        cx.simulate_click(choose, gpui_kit::Modifiers::default());
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { draft, script_editor: Some(editor), .. },
                ..
            }) = &mut app.dialog
            else {
                panic!("the script editor is not open");
            };
            assert!(editor.from_file);
            let kept: Vec<_> = draft.custom_scripts.iter().flatten().collect();
            assert_eq!(kept[0].script_path.as_deref(), Some("scripts/deploy.sh"));
            editor.name.update(cx, |input, cx| input.set_value("lint", window, cx));
            let script_file = editor.file.clone();
            // A name without a file is refused.
            app.submit_dialog(window, cx);
            assert_eq!(
                app.dialog.as_ref().unwrap().error.as_deref(),
                Some("A script needs both a name and a file")
            );
            let path = lint.to_string_lossy().into_owned();
            script_file.update(cx, |input, cx| input.set_value(path, window, cx));
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the settings are saved", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        // On disk as tempest2 keeps it: `scriptPath`, and no inline text.
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(scratch.config.join("repo-settings.json")).unwrap(),
        )
        .unwrap();
        let scripts = saved[&repo.path]["customScripts"].as_array().unwrap();
        assert_eq!(scripts.len(), 2);
        assert_eq!(scripts[0]["scriptPath"], "scripts/deploy.sh");
        assert_eq!(scripts[1]["name"], "lint");
        assert_eq!(scripts[1]["script"], "");
        assert_eq!(scripts[1]["scriptPath"], lint.to_string_lossy().as_ref());
        assert!(!lint.exists(), "nothing is made until it is edited");

        // Open File saves, makes the file that is missing, and opens it in a tab.
        let open_files = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let (_, tree) = app.current_tree(cx).unwrap();
                tree.all_panes()
                    .iter()
                    .flat_map(|pane| &pane.tabs)
                    .filter_map(|tab| tab.editor_file_path.clone())
                    .collect::<Vec<_>>()
            })
        };
        for (index, file) in [(1, lint.clone()), (0, scratch.repo.join("scripts/deploy.sh"))] {
            view.update_in(cx, |app, window, cx| app.open_manage_scripts(repo.clone(), window, cx));
            cx.run_until_parked();
            let open = cx
                .debug_bounds(Box::leak(format!("repo-script-open-file-{index}").into_boxed_str()))
                .expect("a script in a file can be opened in the editor")
                .center();
            cx.simulate_click(open, gpui_kit::Modifiers::default());
            let wanted = file.to_string_lossy().into_owned();
            eventually(cx, "the script's file is open in a tab", |cx| {
                open_files(cx).contains(&wanted)
            });
            view.read_with(cx, |app, _| assert!(app.dialog.is_none()));
        }
        assert_eq!(std::fs::read_to_string(&lint).unwrap(), tempest_core::scripts::NEW_SCRIPT_FILE);
        // The one that was there is as it was.
        assert_eq!(
            std::fs::read_to_string(scratch.repo.join("scripts/deploy.sh")).unwrap(),
            "echo deploying\n"
        );
    }

    #[gpui_kit::test]
    fn a_custom_script_can_be_edited_in_place_with_parameters(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let initial: RepoSettings = serde_json::from_value(serde_json::json!({
            "prepareScript": "",
            "archiveScript": "",
            "customScripts": [
                {
                    "id": "orig-1",
                    "name": "Deploy",
                    "script": "echo old",
                    "parameters": [{ "name": "ENV", "displayName": "Environment" }],
                    "showOutput": true,
                    "runMode": "bottomPane"
                },
                {
                    "id": "orig-2",
                    "name": "Lint",
                    "script": "npm run lint"
                }
            ]
        }))
        .unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.repo_settings.insert(repo.path.clone(), initial))
        });

        // Open Repository Settings and click Edit on the first script.
        view.update_in(cx, |app, window, cx| app.open_manage_scripts(repo.clone(), window, cx));
        cx.run_until_parked();
        let edit = cx.debug_bounds("repo-script-edit-0").expect("Edit button is drawn").center();
        cx.simulate_click(edit, gpui_kit::Modifiers::default());
        cx.run_until_parked();

        // Editor is populated with the existing script and its parameter.
        view.read_with(cx, |app, cx| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            else {
                panic!("script editor should be open");
            };
            assert_eq!(editor.editing_id.as_deref(), Some("orig-1"));
            assert!(!editor.from_file);
            assert_eq!(editor.name.read(cx).value().as_ref(), "Deploy");
            assert_eq!(editor.command.read(cx).value().as_ref(), "echo old");
            assert_eq!(editor.parameters.len(), 1);
            assert_eq!(editor.parameters[0].display_name.read(cx).value().as_ref(), "Environment");
            assert_eq!(editor.parameters[0].name.read(cx).value().as_ref(), "ENV");
        });

        // Escape closes only the script editor, leaving Repository Settings open and draft unchanged.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(matches!(
                &app.dialog,
                Some(DialogState { dialog: Dialog::RepoSettings { script_editor: None, .. }, .. })
            ));
        });

        // Re-open Edit on the first script, modify name, multiline command, and parameters.
        view.update_in(cx, |app, window, cx| app.open_edit_custom_script(0, window, cx));
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| {
            app.add_custom_script_parameter(window, cx);
            let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            else {
                panic!("script editor should be open");
            };
            editor.name.clone().update(cx, |input, cx| input.set_value("Deploy v2", window, cx));
            editor.command.clone().update(cx, |area, cx| {
                area.set_value("", window, cx);
                area.focus(window, cx);
            });
            editor.parameters[0]
                .display_name
                .clone()
                .update(cx, |input, cx| input.set_value("Target Env", window, cx));
            editor.parameters[1]
                .display_name
                .clone()
                .update(cx, |input, cx| input.set_value("Tag", window, cx));
            // Invalid env var name is rejected on Save Changes.
            editor.parameters[1]
                .name
                .clone()
                .update(cx, |input, cx| input.set_value("bad name", window, cx));
        });
        cx.run_until_parked();

        // Enter inside the command textarea inserts a newline instead of submitting.
        cx.simulate_input("echo line1");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("echo line2");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            else {
                panic!("script editor should still be open after Enter in textarea");
            };
            let cmd = editor.command.read(cx).value();
            assert!(cmd.contains("echo line1") && cmd.contains("echo line2"), "{cmd}");
        });

        // Saving with an invalid parameter shows an error and keeps the editor open.
        view.update_in(cx, |app, window, cx| assert!(!app.commit_custom_script(window, cx)));
        view.read_with(cx, |app, _| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            else {
                panic!("script editor should stay open on error");
            };
            assert!(editor.error.is_some());
        });

        // Fix the second parameter and commit via Cmd+S.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            {
                editor.parameters[1]
                    .name
                    .clone()
                    .update(cx, |input, cx| input.set_value("TAG", window, cx));
            }
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-s");
        cx.run_until_parked();

        // The script was updated in place (same position, id, show_output, run_mode).
        view.read_with(cx, |app, _| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { draft, script_editor, .. }, ..
            }) = &app.dialog
            else {
                panic!("dialog should still be open");
            };
            assert!(script_editor.is_none());
            let scripts = draft.custom_scripts.as_ref().unwrap();
            assert_eq!(scripts.len(), 2);
            assert_eq!(scripts[0].id, "orig-1");
            assert_eq!(scripts[0].name, "Deploy v2");
            assert!(scripts[0].script.contains("echo line1\necho line2"));
            assert_eq!(scripts[0].show_output, Some(true));
            assert_eq!(scripts[0].run_mode, Some(tempest_core::types::ScriptRunMode::BottomPane));
            let params = scripts[0].parameters.as_ref().unwrap();
            assert_eq!(params.len(), 2);
            assert_eq!(params[0].display_name, "Target Env");
            assert_eq!(params[0].name, "ENV");
            assert_eq!(params[1].display_name, "Tag");
            assert_eq!(params[1].name, "TAG");
            assert_eq!(scripts[1].id, "orig-2");
        });

        // Deleting a script currently open in the editor closes the editor too.
        view.update_in(cx, |app, window, cx| {
            app.open_edit_custom_script(1, window, cx);
            app.remove_custom_script(1, window, cx);
        });
        view.read_with(cx, |app, _| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { draft, script_editor, .. }, ..
            }) = &app.dialog
            else {
                panic!("dialog should still be open");
            };
            assert!(script_editor.is_none());
            assert_eq!(draft.custom_scripts.as_ref().unwrap().len(), 1);
        });

        // Save Repository Settings and verify persistence on disk.
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the edited script is saved", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(scratch.config.join("repo-settings.json")).unwrap(),
        )
        .unwrap();
        let scripts = saved[&repo.path]["customScripts"].as_array().unwrap();
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts[0]["id"], "orig-1");
        assert_eq!(scripts[0]["name"], "Deploy v2");
        assert_eq!(scripts[0]["showOutput"], true);
        assert_eq!(scripts[0]["runMode"], "bottomPane");
    }

    #[gpui_kit::test]
    fn a_custom_script_test_run_runs_in_the_run_pane(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // Open Repository Settings and start adding a new script (unsaved, even unnamed).
        view.update_in(cx, |app, window, cx| {
            app.open_manage_scripts(repo.clone(), window, cx);
            app.open_new_custom_script(window, cx);
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            {
                editor.command.clone().update(cx, |area, cx| {
                    area.set_value("echo \"draft test $WORKTREE_NAME\"", window, cx)
                });
            }
        });
        cx.run_until_parked();

        let test_run_state = |app: &AppView| -> Option<TestRunState> {
            match &app.dialog {
                Some(DialogState {
                    dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                    ..
                }) => editor.test_run.clone(),
                _ => None,
            }
        };

        // Test Run launches the unsaved script in the Run pane and keeps the dialog open.
        view.update_in(cx, |app, _, cx| app.test_run_custom_script(cx));
        eventually(cx, "test run succeeds in the Run pane", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree)
                    && core.run_pane_output(&worktree, cx).contains("draft test default")
                    && matches!(test_run_state(app), Some(TestRunState::Finished { exit_code: 0 }))
            })
        });

        // A failing command reports its non-zero exit code.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            {
                editor.command.clone().update(cx, |area, cx| area.set_value("exit 7", window, cx));
            }
            app.test_run_custom_script(cx);
        });
        eventually(cx, "failing test run reports exit code 7", |cx| {
            view.read_with(cx, |app, _| {
                matches!(test_run_state(app), Some(TestRunState::Finished { exit_code: 7 }))
            })
        });

        // A long-running test script stopped via Stop reports Stopped (not Failed exit 1).
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            {
                editor.command.clone().update(cx, |area, cx| {
                    area.set_value("echo \"running-long\"; sleep 30", window, cx)
                });
            }
            app.test_run_custom_script(cx);
        });
        eventually(cx, "long test run is running", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).run_pane_output(&worktree, cx).contains("running-long")
                    && matches!(test_run_state(app), Some(TestRunState::Running { .. }))
            })
        });
        view.update_in(cx, |app, _, cx| app.stop_test_run(cx));
        eventually(cx, "stopped test run reports Stopped", |cx| {
            view.read_with(cx, |app, _| matches!(test_run_state(app), Some(TestRunState::Stopped)))
        });

        // Editing the script while a Test Run is running suppresses the stale result.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            {
                editor.command.clone().update(cx, |area, cx| {
                    area.set_value("echo \"stale-run\"; sleep 30", window, cx)
                });
            }
            app.test_run_custom_script(cx);
        });
        eventually(cx, "stale test run is running", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).run_pane_output(&worktree, cx).contains("stale-run")
                    && matches!(test_run_state(app), Some(TestRunState::Running { .. }))
            })
        });
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            {
                editor.command.clone().update(cx, |area, cx| {
                    area.set_value("echo \"newer-draft\"", window, cx);
                });
            }
            // Stop is still available for the running tab, and finishing suppresses stale status.
            app.stop_test_run(cx);
        });
        eventually(cx, "stale test run result is suppressed after draft changed", |cx| {
            view.read_with(cx, |app, _| test_run_state(app).is_none())
        });

        // File mode Test Run also runs the linked file in the Run pane.
        let file = scratch.repo.join("check.sh");
        std::fs::write(&file, "echo \"from-file-script\"\n").unwrap();
        view.update_in(cx, |app, window, cx| {
            app.set_custom_script_mode(true, cx);
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            {
                editor.file.clone().update(cx, |input, cx| {
                    input.set_value("check.sh", window, cx);
                });
            }
            app.test_run_custom_script(cx);
        });
        eventually(cx, "file script test run succeeds", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).run_pane_output(&worktree, cx).contains("from-file-script")
                    && matches!(test_run_state(app), Some(TestRunState::Finished { exit_code: 0 }))
            })
        });

        // Cancelling a Test Run while still Starting prevents spawning a Run tab.
        view.update_in(cx, |app, _, cx| {
            app.test_run_custom_script(cx);
            assert!(matches!(test_run_state(app), Some(TestRunState::Starting { .. })));
            app.stop_test_run(cx);
            assert!(matches!(test_run_state(app), Some(TestRunState::Stopped)));
        });
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(matches!(test_run_state(app), Some(TestRunState::Stopped)));
        });
    }

    #[gpui_kit::test]
    fn a_custom_script_output_behavior_is_configurable_and_persisted(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let worktree = scratch.worktree.clone();
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // 1. Add a custom script with CloseOnComplete via the editor buttons.
        view.update_in(cx, |app, window, cx| {
            app.open_manage_scripts(repo.clone(), window, cx);
            app.open_new_custom_script(window, cx);
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            {
                editor.name.clone().update(cx, |input, cx| input.set_value("Format", window, cx));
                editor
                    .command
                    .clone()
                    .update(cx, |area, cx| area.set_value("echo formatted", window, cx));
            }
        });
        cx.run_until_parked();
        let close_btn = cx
            .debug_bounds("repo-script-output-close-on-complete")
            .expect("Close on complete button is drawn")
            .center();
        cx.simulate_click(close_btn, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| assert!(app.commit_custom_script(window, cx)));
        view.read_with(cx, |app, _| {
            let Some(DialogState { dialog: Dialog::RepoSettings { draft, .. }, .. }) = &app.dialog
            else {
                panic!("Manage Scripts should still be open");
            };
            let scripts = draft.custom_scripts.as_ref().unwrap();
            assert_eq!(scripts.len(), 1);
            assert_eq!(scripts[0].output_behavior, Some(ScriptOutputBehavior::CloseOnComplete));
        });

        // 2. Re-open Edit on the script, verify CloseOnComplete loaded, switch to NotifyOnly,
        //    verify Test Run still opens the Run pane visibly, then save to disk.
        view.update_in(cx, |app, window, cx| app.open_edit_custom_script(0, window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            else {
                panic!("script editor should be open");
            };
            assert_eq!(editor.output_behavior, ScriptOutputBehavior::CloseOnComplete);
        });
        let notify_btn = cx
            .debug_bounds("repo-script-output-notify-only")
            .expect("Notify only button is drawn")
            .center();
        cx.simulate_click(notify_btn, gpui_kit::Modifiers::default());
        cx.run_until_parked();

        // Test Run stays visible in the Run pane even when draft is NotifyOnly.
        view.update_in(cx, |app, _, cx| app.test_run_custom_script(cx));
        eventually(cx, "test run stays visible for NotifyOnly draft", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                core.run_pane_visible(&worktree)
                    && core.run_pane_output(&worktree, cx).contains("formatted")
            })
        });

        // Save the whole Manage Scripts dialog (committing the open editor automatically).
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "Manage Scripts saved", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(scratch.config.join("repo-settings.json")).unwrap(),
        )
        .unwrap();
        let scripts = saved[&repo.path]["customScripts"].as_array().unwrap();
        assert_eq!(scripts[0]["outputBehavior"], "notifyOnly");

        // Refreshed toolbar scripts carry the configured output_behavior.
        eventually(cx, "toolbar scripts refreshed with NotifyOnly", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).scripts.get(&worktree).is_some_and(|list| {
                    list.iter().any(|choice| {
                        choice.name == "Format"
                            && choice.output_behavior == ScriptOutputBehavior::NotifyOnly
                    })
                })
            })
        });

        // 3. Switching back to KeepOpen omits outputBehavior from repo-settings.json.
        view.update_in(cx, |app, window, cx| {
            app.open_manage_scripts(repo.clone(), window, cx);
            app.open_edit_custom_script(0, window, cx);
        });
        cx.run_until_parked();
        let keep_btn = cx
            .debug_bounds("repo-script-output-keep-open")
            .expect("Keep open button is drawn")
            .center();
        cx.simulate_click(keep_btn, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "Manage Scripts saved with KeepOpen", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(scratch.config.join("repo-settings.json")).unwrap(),
        )
        .unwrap();
        let scripts = saved[&repo.path]["customScripts"].as_array().unwrap();
        assert!(scripts[0].get("outputBehavior").is_none());
    }

    #[gpui_kit::test]
    fn test_run_lifecycle_callbacks_notify_the_view(cx: &mut TestAppContext) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let notifications = Arc::new(AtomicUsize::new(0));
        let count = notifications.clone();
        cx.update(|_, cx| {
            cx.observe(&view, move |_, _| {
                count.fetch_add(1, Ordering::Relaxed);
            })
            .detach();
        });

        view.update_in(cx, |app, window, cx| {
            app.open_manage_scripts(repo, window, cx);
            app.open_new_custom_script(window, cx);
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &mut app.dialog
            {
                let launched = LaunchedTarget { from_file: false, target: "echo hi".to_owned() };
                editor.command.clone().update(cx, |area, cx| {
                    area.set_value("echo hi", window, cx);
                });
                editor.test_run = Some(TestRunState::Starting {
                    worktree: scratch.worktree.clone(),
                    tab_id: "run-42".to_owned(),
                    launched,
                });
            }
        });
        cx.run_until_parked();

        notifications.store(0, Ordering::Relaxed);
        view.update(cx, |app, cx| app.on_test_run_started(&scratch.worktree, "run-42", cx));
        cx.run_until_parked();
        assert!(notifications.load(Ordering::Relaxed) >= 1, "on_test_run_started must notify");

        notifications.store(0, Ordering::Relaxed);
        view.update(cx, |app, cx| app.on_test_run_exited("run-42", Some(0), cx));
        cx.run_until_parked();
        assert!(notifications.load(Ordering::Relaxed) >= 1, "on_test_run_exited must notify");

        view.update(cx, |app, _| {
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &mut app.dialog
            {
                editor.test_run = Some(TestRunState::Starting {
                    worktree: scratch.worktree.clone(),
                    tab_id: "run-43".to_owned(),
                    launched: LaunchedTarget { from_file: false, target: "echo hi".to_owned() },
                });
            }
        });
        cx.run_until_parked();
        notifications.store(0, Ordering::Relaxed);
        view.update(cx, |app, cx| app.on_test_run_failed("run-43", "spawn failed", cx));
        cx.run_until_parked();
        assert!(notifications.load(Ordering::Relaxed) >= 1, "on_test_run_failed must notify");
    }

    #[gpui_kit::test]
    fn open_file_uses_updated_script_path_from_open_editor(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let initial: RepoSettings = serde_json::from_value(serde_json::json!({
            "prepareScript": "",
            "archiveScript": "",
            "customScripts": [{ "id": "s1", "name": "deploy", "script": "", "scriptPath": "scripts/a.sh" }],
        }))
        .unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.repo_settings.insert(repo.path.clone(), initial))
        });

        // Open Edit on the file script, change path from a.sh to b.sh, then click the row's Open File.
        view.update_in(cx, |app, window, cx| {
            app.open_manage_scripts(repo.clone(), window, cx);
            app.open_edit_custom_script(0, window, cx);
            if let Some(DialogState {
                dialog: Dialog::RepoSettings { script_editor: Some(editor), .. },
                ..
            }) = &app.dialog
            {
                editor.file.clone().update(cx, |input, cx| {
                    input.set_value("scripts/b.sh", window, cx);
                });
            }
        });
        cx.run_until_parked();
        let open =
            cx.debug_bounds("repo-script-open-file-0").expect("Open File button is drawn").center();
        cx.simulate_click(open, gpui_kit::Modifiers::default());
        let wanted = scratch.repo.join("scripts/b.sh").to_string_lossy().into_owned();
        eventually(cx, "the updated script path b.sh is opened", |cx| {
            view.read_with(cx, |app, cx| {
                let (_, tree) = app.current_tree(cx).unwrap();
                tree.all_panes()
                    .iter()
                    .flat_map(|pane| &pane.tabs)
                    .any(|tab| tab.editor_file_path.as_deref() == Some(wanted.as_str()))
            })
        });
        assert!(scratch.repo.join("scripts/b.sh").exists());
        assert!(!scratch.repo.join("scripts/a.sh").exists(), "stale path must not be created");
    }

    #[gpui_kit::test]
    fn settings_are_saved_and_a_repository_is_refreshed_and_removed(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);

        // Settings take effect at once and are written soon after.
        view.update_in(cx, |app, window, cx| app.run_command("open-settings", window, cx));
        cx.run_until_parked();
        view.update_in(cx, |app, _, cx| {
            assert!(app.settings_open);
            app.change_config(
                |config| {
                    config.editor = Some("nvim".to_owned());
                    config.lsp_disabled = Some(true);
                },
                cx,
            );
            assert_eq!(app.core.read(cx).config.editor.as_deref(), Some("nvim"));
        });
        eventually(cx, "the settings are saved", |_| {
            std::fs::read_to_string(scratch.config.join("config.json"))
                .is_ok_and(|saved| saved.contains(r#""lspDisabled": true"#))
        });
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |app, _| assert!(!app.settings_open));
        let saved = std::fs::read_to_string(scratch.config.join("config.json")).unwrap();
        assert!(saved.contains(r#""editor": "nvim""#), "{saved}");
        // What the settings do not show is kept.
        assert!(saved.contains(r#""defaultPaneKind": "shell""#), "{saved}");

        // A worktree made outside Tempest appears on Refresh Worktrees.
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let other = scratch.repo.parent().unwrap().join("other");
        git(&scratch.repo, &["worktree", "add", "-q", "-b", "other", &other.to_string_lossy()]);
        view.read_with(cx, |app, cx| assert_eq!(app.core.read(cx).worktrees[&repo.id].len(), 1));
        view.update_in(cx, |app, _, cx| app.refresh_repo_worktrees(repo.id.clone(), cx));
        eventually(cx, "the worktree is listed", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).worktrees[&repo.id].len() == 2)
        });

        // Removing asks first, and leaves the files alone.
        view.update_in(cx, |app, window, cx| app.remove_repository(repo.clone(), window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        view.read_with(cx, |app, cx| assert_eq!(app.core.read(cx).repos.len(), 1));
        view.update_in(cx, |app, window, cx| app.remove_repository(repo.clone(), window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Remove");
        eventually(cx, "the repository is gone", |cx| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).repos.is_empty() && app.selected.is_none()
            })
        });
        assert!(scratch.repo.join("notes.txt").exists());
        let listed = std::fs::read_to_string(scratch.config.join("repos.json")).unwrap();
        assert!(!listed.contains("repo"), "{listed}");
    }

    #[gpui_kit::test]
    fn archive_dialog_deletes_or_keeps_branch_and_reports_delete_failure(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let parent = scratch.repo.parent().unwrap();
        let branch_exists = |branch: &str| {
            std::process::Command::new("git")
                .args(["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
                .current_dir(&scratch.repo)
                .status()
                .unwrap()
                .success()
        };

        // Create worktrees in the scratch directory and refresh the app's list.
        let delete_dir = parent.join("delete-me");
        let keep_dir = parent.join("keep-me");
        let detached_dir = parent.join("detached");
        let shared_a_dir = parent.join("shared-a");
        let shared_b_dir = parent.join("shared-b");
        let switched_dir = parent.join("switched");
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "delete-me", &delete_dir.to_string_lossy()],
        );
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "keep-me", &keep_dir.to_string_lossy()],
        );
        git(&scratch.repo, &["worktree", "add", "-q", "--detach", &detached_dir.to_string_lossy()]);
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "shared", &shared_a_dir.to_string_lossy()],
        );
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "other", &shared_b_dir.to_string_lossy()],
        );
        git(&shared_b_dir, &["checkout", "-q", "--ignore-other-worktrees", "shared"]);
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "switched-a", &switched_dir.to_string_lossy()],
        );

        view.update_in(cx, |app, _, cx| app.refresh_repo_worktrees(repo.id.clone(), cx));
        eventually(cx, "the worktrees are listed", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).worktrees[&repo.id].len() == 7)
        });
        let worktree_named = |name: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).worktrees[&repo.id]
                    .iter()
                    .find(|ws| ws.name == name)
                    .unwrap()
                    .clone()
            })
        };

        // 0. Submitting while branch lookup is still Pending is ignored, and
        // reopening the same worktree allocates a distinct dialog instance id.
        let ws_delete = worktree_named("delete-me", cx);
        view.update_in(cx, |app, window, cx| {
            app.open_archive_worktree(ws_delete.clone(), window, cx);
            let first_id = app.dialog.as_ref().unwrap().id;
            assert!(matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::Archive { branch: ArchiveBranchState::Pending, .. },
                    busy: false,
                    ..
                })
            ));
            app.submit_dialog(window, cx);
            // Still pending and not busy: submit was guarded.
            assert!(!app.dialog.as_ref().unwrap().busy);
            app.close_dialog(window, cx);
            app.open_archive_worktree(ws_delete.clone(), window, cx);
            assert_ne!(app.dialog.as_ref().unwrap().id, first_id);
        });

        // 1. Checked by default: archiving deletes the branch.
        eventually(cx, "deletable branch is loaded", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            branch: ArchiveBranchState::Ready(Some(b)),
                            delete_branch: true,
                            ..
                        },
                        ..
                    }) if b.name == "delete-me"
                )
            })
        });
        if cfg!(debug_assertions) {
            assert!(cx.debug_bounds("archive-delete-branch").is_some(), "checkbox is shown");
        }
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "delete-me is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!delete_dir.exists());
        assert!(!branch_exists("delete-me"));
        view.read_with(cx, |app, cx| {
            assert_eq!(
                app.notice.clone_text().or_else(|| app.core.read(cx).notice.clone_text()),
                None
            )
        });

        // 2. Unchecking the checkbox via click keeps the branch.
        let ws_keep = worktree_named("keep-me", cx);
        view.update_in(cx, |app, window, cx| app.open_archive_worktree(ws_keep, window, cx));
        eventually(cx, "keep-me branch is loaded", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            branch: ArchiveBranchState::Ready(Some(b)),
                            delete_branch: true,
                            ..
                        },
                        ..
                    }) if b.name == "keep-me"
                )
            })
        });
        if cfg!(debug_assertions) {
            let checkbox =
                cx.debug_bounds("archive-delete-branch").expect("checkbox is drawn").center();
            cx.simulate_click(checkbox, gpui_kit::Modifiers::default());
            cx.run_until_parked();
        } else {
            view.update_in(cx, |app, _, cx| {
                if let Some(DialogState { dialog: Dialog::Archive { delete_branch, .. }, .. }) =
                    &mut app.dialog
                {
                    *delete_branch = false;
                    cx.notify();
                }
            });
        }
        view.read_with(cx, |app, _| {
            assert!(matches!(
                &app.dialog,
                Some(DialogState { dialog: Dialog::Archive { delete_branch: false, .. }, .. })
            ));
        });
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "keep-me is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!keep_dir.exists());
        assert!(branch_exists("keep-me"));
        view.read_with(cx, |app, cx| {
            assert_eq!(
                app.notice.clone_text().or_else(|| app.core.read(cx).notice.clone_text()),
                None
            )
        });

        // 3. Detached HEAD completes lookup with Ready(None) and hides the checkbox.
        let ws_detached = worktree_named("detached", cx);
        view.update_in(cx, |app, window, cx| app.open_archive_worktree(ws_detached, window, cx));
        eventually(cx, "detached branch lookup completes", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive { branch: ArchiveBranchState::Ready(None), .. },
                        ..
                    })
                )
            })
        });
        if cfg!(debug_assertions) {
            assert!(cx.debug_bounds("archive-delete-branch").is_none(), "checkbox is hidden");
        }
        view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));

        // 4. Switching branches after the dialog opens preserves both branches and shows a notice.
        let ws_switched = worktree_named("switched", cx);
        view.update_in(cx, |app, window, cx| app.open_archive_worktree(ws_switched, window, cx));
        eventually(cx, "switched-a branch is loaded", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            branch: ArchiveBranchState::Ready(Some(b)),
                            delete_branch: true,
                            ..
                        },
                        ..
                    }) if b.name == "switched-a"
                )
            })
        });
        git(&switched_dir, &["checkout", "-q", "-b", "switched-b"]);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "switched is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!switched_dir.exists());
        assert!(branch_exists("switched-a"));
        assert!(branch_exists("switched-b"));
        view.read_with(cx, |app, cx| {
            let notice = app
                .notice
                .clone_text()
                .or_else(|| app.core.read(cx).notice.clone_text())
                .expect("stale branch mismatch is shown");
            assert!(notice.contains("switched-a"), "{notice}");
        });
        view.update(cx, |app, cx| {
            app.notice.clear();
            app.core.update(cx, |core, _| core.notice.clear());
        });

        // 5. If deleting the branch fails, the archive still finishes and shows a notice.
        let ws_shared = worktree_named("shared-a", cx);
        view.update_in(cx, |app, window, cx| app.open_archive_worktree(ws_shared, window, cx));
        eventually(cx, "shared branch is loaded", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::Archive {
                            branch: ArchiveBranchState::Ready(Some(b)),
                            delete_branch: true,
                            ..
                        },
                        ..
                    }) if b.name == "shared"
                )
            })
        });
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "shared-a is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!shared_a_dir.exists());
        assert!(branch_exists("shared"));
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let notice = app
                .notice
                .clone_text()
                .or_else(|| core.notice.clone_text())
                .expect("branch delete error is shown");
            assert!(notice.contains("shared"), "{notice}");
            assert!(!core.worktrees[&repo.id].iter().any(|ws| ws.name == "shared-a"));
        });
    }

    /// Open the archive dialog of the worktree at `path` and wait until it has
    /// looked: whether it has found uncommitted changes.
    fn ask_to_archive(
        view: &Entity<AppView>,
        path: &str,
        cx: &mut VisualTestContext,
    ) -> Option<bool> {
        view.update_in(cx, |app, window, cx| {
            let all = app.core.read(cx).worktrees.values().flatten();
            let worktree = all.clone().find(|worktree| worktree.path == path).unwrap().clone();
            app.open_archive_worktree(worktree, window, cx);
        });
        let mut found = None;
        eventually(cx, "the dialog has looked", |cx| {
            view.read_with(cx, |app, _| match &app.dialog.as_ref().unwrap().dialog {
                Dialog::Archive { branch: ArchiveBranchState::Ready(_), uncommitted, .. } => {
                    found = *uncommitted;
                    true
                }
                _ => false,
            })
        });
        found
    }

    /// Wait until the dialog says that changes turned up, and return how.
    fn changes_turned_up(view: &Entity<AppView>, cx: &mut VisualTestContext) -> String {
        let mut said = None;
        eventually(cx, "the dialog asks again", |cx| {
            said = view.read_with(cx, |app, _| match app.dialog.as_ref() {
                Some(DialogState {
                    busy: false,
                    dialog: Dialog::Archive { dirty_warning, dirty_confirmed: false, .. },
                    ..
                }) => dirty_warning.clone(),
                _ => None,
            });
            said.is_some()
        });
        said.unwrap()
    }

    fn confirm_discarding(view: &Entity<AppView>, cx: &mut VisualTestContext) {
        view.update_in(cx, |app, window, cx| {
            // Not without the box being ticked.
            app.submit_dialog(window, cx);
            let state = app.dialog.as_mut().unwrap();
            assert!(!state.busy && state.error.as_deref().unwrap().contains("before archiving"));
            let Dialog::Archive { dirty_confirmed, .. } = &mut state.dialog else {
                panic!("the archive dialog is open");
            };
            *dirty_confirmed = true;
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the worktree is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
    }

    #[gpui_kit::test]
    fn changes_the_archive_script_makes_are_asked_about(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let path = add_second_worktree(&scratch, "done", &view, cx);
        let runs = scratch.config.join("script-runs");
        let script = format!("echo hello > handoff.txt; echo ran >> '{}'", runs.display());
        set_archive_script(&scratch, &script, &view, cx);
        let runs = || std::fs::read_to_string(&runs).unwrap_or_default().lines().count();
        view.update_in(cx, |app, window, cx| app.select_worktree(&path, window, cx));
        cx.run_until_parked();
        let core = view.read_with(cx, |app, _| app.core.clone());
        let has_tabs = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| app.current_pane(cx).is_some_and(|it| !it.tabs.is_empty()))
        };
        assert!(has_tabs(cx));
        // One of its tabs in a window of its own.
        view.update_in(cx, |app, window, cx| {
            app.open_tab_of_kind(PaneTabKind::Shell, false, false, window, cx);
            let pane = app.current_pane(cx).unwrap();
            let (pane, tab) = (pane.id.clone(), pane.tabs[0].id.clone());
            app.move_tab_to_new_window(&pane, &tab, None, cx);
        });
        let detached_tabs = |cx: &mut VisualTestContext| {
            core.read_with(cx, |core, _| {
                let window = core.windows.iter().find(|window| window.detached)?;
                let tree = window.detached_tree.as_ref()?;
                Some(tree.all_panes().iter().map(|pane| pane.tabs.len()).sum::<usize>())
            })
        };
        eventually(cx, "the tab has its own window", |cx| detached_tabs(cx) == Some(1));
        core.update(cx, |core, _| {
            core.moved_worktrees.set(tempest_core::move_to_host::MovedWorktreeRecord {
                local_path: path.clone(),
                machine: "box".to_owned(),
                host_path: "/home/me/app".to_owned(),
                branch: "done".to_owned(),
                commit: "0".repeat(40),
                remote: "origin".to_owned(),
                moved_at: String::new(),
                agent_carry: None,
            });
        });

        assert_eq!(ask_to_archive(&view, &path, cx), Some(false));
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        let said = changes_turned_up(&view, cx);
        assert!(said.contains("archive script may have written them"), "{said}");
        let handoff = Path::new(&path).join("handoff.txt");
        assert!(handoff.exists());
        // Its tabs were ended for the script, and wait for the answer. Were the
        // app quit now, it would still be known where the worktree was moved to.
        assert!(!has_tabs(cx) && detached_tabs(cx).is_none());
        // So would what its other window had open.
        core.read_with(cx, |core, _| {
            let saved = core.snapshot_windows_for_persistence().unwrap();
            let other = saved.iter().find(|window| window.detached).unwrap();
            assert!(other.pane_tree.is_some());
        });
        core.read_with(cx, |core, _| assert!(core.moved_worktrees.get(&path).is_some()));

        // Kept: the windows get its tabs back, and it is what it was.
        view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
        cx.run_until_parked();
        assert!(has_tabs(cx) && handoff.exists());
        assert_eq!(detached_tabs(cx), Some(1));
        core.read_with(cx, |core, _| {
            assert!(core.moved_worktrees.get(&path).is_some() && core.set_aside.is_empty());
            assert!(core.logins_deleted.is_empty(), "its browser is still signed in");
        });

        // Archived after all, now that the file is known of. That is another
        // archive, so the script runs again, but not once more to go on with it.
        assert_eq!(runs(), 1);
        std::fs::remove_file(&handoff).unwrap();
        assert_eq!(ask_to_archive(&view, &path, cx), Some(false));
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        changes_turned_up(&view, cx);
        assert_eq!(runs(), 2);
        confirm_discarding(&view, cx);
        assert!(!Path::new(&path).exists() && runs() == 2);
        core.read_with(cx, |core, _| {
            assert!(core.moved_worktrees.get(&path).is_none() && core.set_aside.is_empty());
            assert_eq!(core.logins_deleted, [path.as_str()]);
        });
    }

    #[gpui_kit::test]
    fn a_worktree_the_archive_script_makes_inside_keeps_the_outer_one(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let asked = add_second_worktree(&scratch, "asked", &view, cx);
        let unasked = add_second_worktree(&scratch, "unasked", &view, cx);
        std::fs::write(scratch.repo.join(".git/info/exclude"), ".claude/\n").unwrap();
        let runs = scratch.config.join("script-runs");
        let script = format!(
            "echo ran >> '{}'; git worktree add -q --detach .claude/worktrees/child \
             && echo work > .claude/worktrees/child/work.txt",
            runs.display()
        );
        set_archive_script(&scratch, &script, &view, cx);
        let runs = || std::fs::read_to_string(&runs).unwrap().lines().count();
        let work = |path: &str| Path::new(path).join(".claude/worktrees/child/work.txt");
        let has_tabs = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| app.current_pane(cx).is_some_and(|it| !it.tabs.is_empty()))
        };

        // From the dialog, which says why, and has nothing to be confirmed.
        assert_eq!(ask_to_archive(&view, &asked, cx), Some(false));
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        let mut said = None;
        eventually(cx, "the dialog says why it is kept", |cx| {
            said = view.read_with(cx, |app, _| {
                let state = app.dialog.as_ref().unwrap();
                let Dialog::Archive { dirty_warning: None, .. } = &state.dialog else {
                    panic!("it is not taken for uncommitted changes");
                };
                state.error.clone()
            });
            said.is_some()
        });
        assert_eq!(
            said.unwrap(),
            "Kept wt-asked: it holds other worktrees (\".claude/worktrees/child\")."
        );
        assert!(work(&asked).exists());
        // Once that is dealt with, trying again goes on from there. Run again,
        // the script would make another.
        let child = Path::new(&asked).join(".claude/worktrees/child");
        git(&scratch.repo, &["worktree", "remove", "--force", &child.to_string_lossy()]);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the worktree is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!Path::new(&asked).exists() && runs() == 1);

        // Without one, as when an agent asked or a pull request is done. That it
        // was agreed to lose changes does not go for a worktree.
        let core = view.read_with(cx, |app, _| app.core.clone());
        view.update_in(cx, |app, window, cx| app.select_worktree(&unasked, window, cx));
        cx.run_until_parked();
        assert!(has_tabs(cx));
        core.update(cx, |core, cx| {
            let worktree = core.worktrees.values().flatten().find(|it| it.path == unasked);
            let worktree = worktree.unwrap().clone();
            core.archive_worktree_now(
                worktree,
                None,
                UnsavedWork::Discard { changes: true, submodules: true },
                cx,
            );
        });
        eventually(cx, "the user is told", |cx| {
            core.read_with(cx, |core, _| {
                core.notice.clone_text().is_some_and(|notice| {
                    notice.contains("Kept wt-unasked: it holds other worktrees")
                })
            })
        });
        assert!(work(&unasked).exists());
        assert!(has_tabs(cx), "it has its tabs back");
        core.read_with(cx, |core, _| assert!(core.set_aside.is_empty()));
    }

    #[gpui_kit::test]
    fn retrying_in_the_archive_dialog_skips_a_script_that_succeeded_and_reruns_one_that_failed(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let locked = add_second_worktree(&scratch, "locked", &view, cx);
        let runs = scratch.config.join("script-runs");
        set_archive_script(&scratch, &format!("echo ran >> '{}'", runs.display()), &view, cx);
        let count = |file: &Path| std::fs::read_to_string(file).unwrap_or_default().lines().count();

        // Script succeeds, then git refuses to remove the locked worktree.
        git(Path::new(&locked), &["worktree", "lock", "."]);
        assert_eq!(ask_to_archive(&view, &locked, cx), Some(false));
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the dialog shows the removal error", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| !s.busy && s.error.is_some())
            })
        });
        assert!(Path::new(&locked).exists());
        assert_eq!(count(&runs), 1);

        // Unlocking and retrying from the same dialog must not run the script again.
        git(Path::new(&locked), &["worktree", "unlock", "."]);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the worktree is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!Path::new(&locked).exists());
        assert_eq!(count(&runs), 1);

        // If the archive script itself fails, retrying from the same dialog runs it again.
        let failing = add_second_worktree(&scratch, "failing", &view, cx);
        let log = scratch.config.join("script-runs-2");
        let block = scratch.config.join("script-block");
        std::fs::write(&block, "block").unwrap();
        let script = format!("echo ran >> '{}'; [ ! -e '{}' ]", log.display(), block.display());
        set_archive_script(&scratch, &script, &view, cx);
        assert_eq!(ask_to_archive(&view, &failing, cx), Some(false));
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the dialog shows the script failure", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.as_ref().is_some_and(|s| {
                    !s.busy
                        && s.error.as_deref().is_some_and(|e| e.contains("Archive script failed"))
                })
            })
        });
        assert!(Path::new(&failing).exists());
        assert_eq!(count(&log), 1);

        std::fs::remove_file(&block).unwrap();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the worktree is archived after script succeeds", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!Path::new(&failing).exists());
        assert_eq!(count(&log), 2);
    }

    #[gpui_kit::test]
    fn commits_in_a_submodule_are_told_of_before_anything_is_ended(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let runs = scratch.config.join("script-runs");
        let script = format!("echo ran >> '{}'", runs.display());
        set_archive_script(&scratch, &script, &view, cx);
        // A repository committed in the worktree, with a commit of its own.
        let with_commit = |name: &str, cx: &mut VisualTestContext| {
            let path = add_second_worktree(&scratch, name, &view, cx);
            let library = Path::new(&path).join("library");
            std::fs::create_dir(&library).unwrap();
            let who = ["-c", "user.name=T", "-c", "user.email=t@e.test"];
            let commit = ["commit", "-q", "--no-gpg-sign", "--allow-empty", "-m", "own"];
            git(&library, &["init", "-q"]);
            git(&library, &[&who[..], &commit].concat());
            path
        };
        let commit = |path: &str| {
            let who = ["-c", "user.name=T", "-c", "user.email=t@e.test"];
            git(Path::new(path), &["-c", "advice.addEmbeddedRepo=false", "add", "library"]);
            let commit = ["commit", "-q", "--no-gpg-sign", "-m", "library"];
            git(Path::new(path), &[&who[..], &commit].concat());
        };

        let path = with_commit("told", cx);
        commit(&path);
        assert_eq!(ask_to_archive(&view, &path, cx), Some(false));
        cx.run_until_parked();
        assert!(cx.debug_bounds("archive-submodules").is_some());
        assert!(cx.debug_bounds("archive-uncommitted").is_none());
        view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));

        // Turned up since the dialog looked: asked about, and the script not run.
        let path = with_commit("later", cx);
        let library = Path::new(&path).join("library");
        let away = scratch.config.join("library");
        std::fs::rename(&library, &away).unwrap();
        assert_eq!(ask_to_archive(&view, &path, cx), Some(false));
        std::fs::rename(&away, &library).unwrap();
        commit(&path);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        let said = changes_turned_up(&view, cx);
        assert!(said.contains("a submodule or other repository in it has commits"), "{said}");
        assert!(!runs.exists() && library.exists());
        confirm_discarding(&view, cx);
        assert!(runs.exists() && !Path::new(&path).exists());
    }

    #[gpui_kit::test]
    fn a_worktree_with_unsaved_edits_in_an_editor_is_not_archived(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let path = add_second_worktree(&scratch, "done", &view, cx);
        set_archive_script(&scratch, "echo hello > handoff.txt", &view, cx);
        let editor = edit_unsaved(&view, &path, cx);

        ask_to_archive(&view, &path, cx);
        view.update_in(cx, |app, window, cx| {
            app.submit_dialog(window, cx);
            let state = app.dialog.as_ref().unwrap();
            let error = state.error.as_deref().unwrap();
            assert!(!state.busy && error.contains("unsaved editor changes"), "{error}");
        });
        cx.run_until_parked();
        assert!(editor.read_with(cx, |editor, _| editor.is_dirty()));
        assert!(!Path::new(&path).join("handoff.txt").exists(), "nothing was begun");
    }

    #[gpui_kit::test]
    fn closing_the_window_of_a_dialog_that_asks_keeps_the_worktree(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let path = add_second_worktree(&scratch, "done", &view, cx);
        set_archive_script(&scratch, "echo hello > handoff.txt", &view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        view.update_in(cx, |app, window, cx| {
            app.select_worktree(&path, window, cx);
            app.open_tab_of_kind(PaneTabKind::Shell, false, false, window, cx);
            let pane = app.current_pane(cx).unwrap();
            let (pane, tab) = (pane.id.clone(), pane.tabs[0].id.clone());
            app.move_tab_to_new_window(&pane, &tab, None, cx);
        });
        let other_has_tabs = |cx: &mut VisualTestContext| {
            core.read_with(cx, |core, _| {
                core.windows.iter().any(|window| window.detached && window.detached_tree.is_some())
            })
        };
        eventually(cx, "the tab has its own window", |cx| other_has_tabs(cx));

        ask_to_archive(&view, &path, cx);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        changes_turned_up(&view, cx);
        assert!(!other_has_tabs(cx));
        view.update_in(cx, |app, window, cx| {
            assert!(app.handle_window_should_close(window, cx));
            window.remove_window();
        });
        eventually(cx, "the other window has its tab back", |cx| other_has_tabs(cx));
        core.read_with(cx, |core, _| assert!(core.set_aside.is_empty()));
        assert!(Path::new(&path).join("handoff.txt").exists());
    }

    #[gpui_kit::test]
    fn the_archive_dialog_says_what_is_lost_and_asks_about_what_came_later(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let known = add_second_worktree(&scratch, "known", &view, cx);
        let later = add_second_worktree(&scratch, "later", &view, cx);
        let ran = scratch.config.join("script-ran");
        set_archive_script(&scratch, &format!("touch '{}'", ran.display()), &view, cx);

        // Said when it opens: archiving from it is agreeing.
        std::fs::write(Path::new(&known).join("notes.txt"), "changed\n").unwrap();
        assert_eq!(ask_to_archive(&view, &known, cx), Some(true));
        if cfg!(debug_assertions) {
            assert!(cx.debug_bounds("archive-uncommitted").is_some());
        }
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the worktree is archived", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        assert!(!Path::new(&known).exists());

        // Made while it is open: nothing has been ended yet when it asks.
        std::fs::remove_file(&ran).unwrap();
        view.update_in(cx, |app, window, cx| app.select_worktree(&later, window, cx));
        assert_eq!(ask_to_archive(&view, &later, cx), Some(false));
        if cfg!(debug_assertions) {
            assert!(cx.debug_bounds("archive-uncommitted").is_none());
        }
        std::fs::write(Path::new(&later).join("notes.txt"), "changed\n").unwrap();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        let said = changes_turned_up(&view, cx);
        assert!(!said.contains("script"), "it has not run: {said}");
        assert!(!ran.exists());
        view.read_with(cx, |app, cx| assert!(app.core.read(cx).trees.contains_key(&later)));
        confirm_discarding(&view, cx);
        assert!(!Path::new(&later).exists() && ran.exists());
    }

    /// Right-click the worktree's row in the sidebar.
    fn open_worktree_menu(
        view: &gpui_kit::Entity<AppView>,
        path: &str,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        let id = view.read_with(cx, |app, cx| {
            app.core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|ws| ws.path == path)
                .unwrap()
                .id
                .clone()
        });
        let row: &'static str = format!("worktree-{id}").leak();
        let place = cx.debug_bounds(row).expect("the worktree's row is drawn").center();
        cx.simulate_mouse_down(place, gpui_kit::MouseButton::Right, gpui_kit::Modifiers::default());
        cx.simulate_mouse_up(place, gpui_kit::MouseButton::Right, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(app.context_menu.is_some(), "the menu is open"));
    }

    #[gpui_kit::test]
    fn a_worktrees_branch_name_is_copied_from_its_menu(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let path = scratch.worktree.clone();
        eventually(cx, "the sidebar knows the branch", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .sidebar_info
                    .get(&path)
                    .and_then(|info| info.bookmark_name.as_deref())
                    == Some("main")
            })
        });
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("before".into()));
        open_worktree_menu(&view, &path, cx);
        let item = cx.debug_bounds("menu-copy-branch").expect("the item is offered").center();
        cx.simulate_click(item, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(app.context_menu.is_none(), "the menu closed"));
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("main"));
    }

    #[gpui_kit::test]
    fn a_worktree_is_given_a_title_from_its_menu_and_from_outside(cx: &mut TestAppContext) {
        use tempest_core::worktree_titles::{self, TitleSource, WorktreeTitle};
        let (scratch, view, cx) = app_on_repo(cx);
        let path = scratch.worktree.clone();
        let paths = tempest_core::config::Paths::new(&scratch.config);
        let title = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .worktrees
                    .values()
                    .flatten()
                    .find(|ws| ws.path == path)
                    .unwrap()
                    .title
                    .clone()
            })
        };

        // Even the repository's own worktree, which cannot be moved, can be
        // called something.
        open_worktree_menu(&view, &path, cx);
        assert!(cx.debug_bounds("menu-rename").is_none(), "its directory stays where it is");
        let item = cx.debug_bounds("menu-title").expect("the item is offered").center();
        cx.simulate_click(item, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| {
            assert!(app.context_menu.is_none(), "the menu closed");
            let Some(DialogState { dialog: Dialog::Title { title, .. }, .. }) = &app.dialog else {
                panic!("the dialog that asks for a title is open");
            };
            title.update(cx, |input, cx| input.set_value("  Fix login loop ", window, cx));
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the worktree goes by its title", |cx| {
            title(cx).as_deref() == Some("Fix login loop")
        });
        view.read_with(cx, |app, _| assert!(app.dialog.is_none(), "the dialog closed"));
        assert_eq!(
            worktree_titles::load(&paths)[&path],
            WorktreeTitle { title: "Fix login loop".into(), by: TitleSource::User }
        );

        // The dialog starts from the title, and emptied takes it away.
        view.update_in(cx, |app, window, cx| {
            let worktree = app
                .core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|ws| ws.path == path)
                .unwrap()
                .clone();
            app.open_title_worktree(worktree, window, cx);
            let Some(DialogState { dialog: Dialog::Title { title, .. }, .. }) = &app.dialog else {
                panic!("the dialog that asks for a title is open");
            };
            assert_eq!(title.read(cx).value().as_ref(), "Fix login loop");
            title.update(cx, |input, cx| input.set_value("", window, cx));
            app.submit_dialog(window, cx);
        });
        eventually(cx, "the worktree goes by its name again", |cx| title(cx).is_none());
        assert!(worktree_titles::load(&paths).is_empty());

        // A title an agent's tool gives it is read when the app next looks.
        worktree_titles::set(&paths, &path, Some("Agent's idea"), TitleSource::Agent).unwrap();
        view.update(cx, |app, cx| app.refresh_worktrees(cx));
        eventually(cx, "the agent's title is shown", |cx| {
            title(cx).as_deref() == Some("Agent's idea")
        });

        // Looking at it and pressing Rename does not make it the user's own.
        view.update_in(cx, |app, window, cx| {
            let worktree = app
                .core
                .read(cx)
                .worktrees
                .values()
                .flatten()
                .find(|ws| ws.path == path)
                .unwrap()
                .clone();
            app.open_title_worktree(worktree, window, cx);
            app.submit_dialog(window, cx);
            assert!(app.dialog.is_none(), "closed at once, with nothing to save");
        });
        assert_eq!(worktree_titles::load(&paths)[&path].by, TitleSource::Agent);
    }

    #[gpui_kit::test]
    fn no_branch_name_is_offered_for_a_detached_head(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let path = scratch.worktree.clone();
        eventually(cx, "the sidebar knows the branch", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).sidebar_info.contains_key(&path))
        });
        git(&scratch.repo, &["checkout", "-q", "--detach"]);
        // Read again as the sidebar's refresh does, without waiting for it.
        let target = view.read_with(cx, |app, cx| {
            let manager = app.core.read(cx).manager.as_ref().unwrap().lock();
            manager.sidebar_targets().into_iter().find(|t| t.worktree_path == path).unwrap()
        });
        let info = target.info().expect("git answers");
        assert_eq!(info.bookmark_name, None);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.sidebar_info.insert(path.clone(), info);
                cx.notify();
            });
            cx.notify();
        });
        open_worktree_menu(&view, &path, cx);
        assert!(cx.debug_bounds("menu-copy-branch").is_none(), "nothing to copy");
        assert!(cx.debug_bounds("menu-hide").is_some(), "the rest of the menu is there");
    }

    #[test]
    fn about_version_formats_release_and_dev_channels() {
        assert_eq!(format_about_version("0.28.0", "stable"), "Version 0.28.0");
        assert_eq!(format_about_version("0.28.0", "dev"), "Version 0.28.0 (dev)");
        assert!(about_version().contains(env!("CARGO_PKG_VERSION")));
        assert_eq!(ABOUT_URL, "https://gotempest.net");
        assert_eq!(ABOUT_URL_DISPLAY, "gotempest.net");
    }

    #[gpui_kit::test]
    fn about_dialog_clicks_url_card_backdrop_and_close_button(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);

        view.update_in(cx, |app, window, cx| app.run_command("about", window, cx));
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(app.about.is_some()));

        if cfg!(debug_assertions) {
            assert!(cx.debug_bounds("about-dialog").is_some(), "card is drawn");
            assert!(cx.debug_bounds("about-backdrop").is_some(), "backdrop is drawn");

            // Clicking inside the card does not dismiss About.
            let card_body = cx.debug_bounds("about-version").expect("version is drawn").center();
            cx.simulate_click(card_body, gpui_kit::Modifiers::default());
            cx.run_until_parked();
            view.read_with(cx, |app, _| assert!(app.about.is_some(), "card click keeps it open"));

            // Clicking the website opens https://gotempest.net and keeps About open.
            let url = cx.debug_bounds("about-url").expect("url is drawn").center();
            cx.simulate_click(url, gpui_kit::Modifiers::default());
            cx.run_until_parked();
            assert_eq!(cx.opened_url().as_deref(), Some(ABOUT_URL));
            view.read_with(cx, |app, _| assert!(app.about.is_some()));

            // Clicking Close dismisses About.
            let close = cx.debug_bounds("about-close").expect("close button is drawn").center();
            cx.simulate_click(close, gpui_kit::Modifiers::default());
            cx.run_until_parked();
            view.read_with(cx, |app, _| assert!(app.about.is_none(), "Close button dismisses"));

            // Clicking the backdrop outside the card dismisses About.
            view.update_in(cx, |app, window, cx| app.run_command("about", window, cx));
            cx.run_until_parked();
            let outside = gpui_kit::point(px(10.), px(10.));
            let card = cx.debug_bounds("about-dialog").expect("card is drawn");
            assert!(!card.contains(&outside));
            cx.simulate_click(outside, gpui_kit::Modifiers::default());
            cx.run_until_parked();
            view.read_with(cx, |app, _| assert!(app.about.is_none(), "backdrop click dismisses"));
        }

        // Escape and Enter both dismiss About when Close is focused.
        view.update_in(cx, |app, window, cx| app.run_command("about", window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(app.about.is_none()));

        view.update_in(cx, |app, window, cx| app.run_command("about", window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |app, _| assert!(app.about.is_none()));
    }

    #[gpui_kit::test]
    fn new_worktree_suggests_remote_branches_only_when_asked(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let repo_id = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].id.clone());
        git(&scratch.repo, &["branch", "rebase-local"]);
        git(&scratch.repo, &["update-ref", "refs/remotes/origin/rebase-remote", "HEAD"]);

        view.update_in(cx, |app, window, cx| app.open_new_worktree(&repo_id, window, cx));
        eventually(cx, "the branches are listed", |cx| {
            view.read_with(cx, |app, _| {
                matches!(&app.dialog, Some(DialogState { dialog: Dialog::New { branches, .. }, .. })
                    if branches.iter().any(|option| option.name == "rebase-remote" && !option.local))
            })
        });
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::New { branch, .. }, .. }) = &app.dialog else {
                panic!("the New Worktree dialog is open");
            };
            branch.update(cx, |input, cx| input.set_value("rebase", window, cx));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("branch-suggestion-0").is_some(), "the local branch is offered");
        assert!(cx.debug_bounds("branch-suggestion-1").is_none(), "the remote one is not");

        // From the Name field, Tab reaches Branch and then the toggle; Space checks it.
        cx.simulate_keystrokes("tab tab");
        cx.run_until_parked();
        let space = gpui_kit::Keystroke::parse("space").unwrap();
        cx.simulate_event(gpui_kit::KeyDownEvent {
            keystroke: space.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(gpui_kit::KeyUpEvent { keystroke: space });
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(matches!(
                &app.dialog,
                Some(DialogState { dialog: Dialog::New { show_remote: true, .. }, .. })
            ));
        });
        assert!(cx.debug_bounds("branch-suggestion-1").is_some(), "now the remote one is too");
    }

    #[gpui_kit::test]
    fn about_dialog_preserves_active_form_traps_tab_and_restores_focus(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let repo_id = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].id.clone());

        // Start a New Worktree form and type a draft into its focused input.
        view.update_in(cx, |app, window, cx| app.open_new_worktree(&repo_id, window, cx));
        cx.run_until_parked();
        cx.simulate_input("draft-ws");
        cx.run_until_parked();
        let form_focus = cx.update(|window, cx| window.focused(cx)).expect("form input focused");

        // Opening About preserves the in-progress dialog and moves focus into About.
        view.update_in(cx, |app, window, cx| app.run_command("about", window, cx));
        cx.run_until_parked();
        cx.update(|window, cx| {
            let app = view.read(cx);
            let about = app.about.as_ref().expect("About is open");
            assert!(about.close_focus.is_focused(window), "Close is focused initially");
            assert!(!form_focus.is_focused(window), "form input lost focus while About is open");
            assert!(matches!(app.dialog, Some(DialogState { dialog: Dialog::New { .. }, .. })));
        });

        // Tab moves from Close to the website link; Enter opens the URL without closing About.
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let about = view.read(cx).about.as_ref().expect("About is open");
            assert!(about.url_focus.is_focused(window), "Tab moved focus to URL link");
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some(ABOUT_URL));
        view.read_with(cx, |app, _| assert!(app.about.is_some(), "Enter on URL keeps About open"));

        // Tab and Shift-Tab stay trapped inside About instead of reaching the form behind it.
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let about = view.read(cx).about.as_ref().expect("About is open");
            assert!(about.close_focus.is_focused(window), "Tab wrapped back to Close");
            assert!(!form_focus.is_focused(window), "Tab never escaped to form behind About");
        });
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let about = view.read(cx).about.as_ref().expect("About is open");
            assert!(about.url_focus.is_focused(window), "Shift-Tab moved back to URL link");
            assert!(!form_focus.is_focused(window), "Shift-Tab never escaped behind About");
        });

        // Dismissing About restores focus to the form input and preserves the draft.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let app = view.read(cx);
            assert!(app.about.is_none());
            assert!(form_focus.is_focused(window), "focus returned to the New Worktree input");
            let Some(DialogState { dialog: Dialog::New { name, .. }, .. }) = &app.dialog else {
                panic!("New Worktree dialog should still be open");
            };
            assert_eq!(name.read(cx).value().as_ref(), "draft-ws");
        });
    }

    #[gpui_kit::test]
    fn about_dialog_overlays_settings_palette_and_find_and_restores_focus(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);

        // 1. Settings with a focused field and a pending shortcut recording.
        view.update_in(cx, |app, window, cx| {
            app.run_command("open-settings", window, cx);
            app.recording_key = Some("split-pane");
            let input = app.argument_inputs.as_ref().unwrap().of("claude").unwrap();
            input.update(cx, |input, cx| input.focus(window, cx));
        });
        cx.run_until_parked();
        let settings_focus =
            cx.update(|window, cx| window.focused(cx)).expect("Settings input focused");

        view.update_in(cx, |app, window, cx| app.run_command("about", window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let app = view.read(cx);
            assert!(app.about.is_none(), "About closed first");
            assert!(app.settings_open, "Settings stayed open");
            assert_eq!(app.recording_key, Some("split-pane"), "shortcut recording survived");
            assert!(settings_focus.is_focused(window), "Settings input regained focus");
        });
        view.update(cx, |app, cx| {
            app.recording_key = None;
            app.settings_open = false;
            cx.notify();
        });
        cx.run_until_parked();

        // 2. Command Palette (deferred priority 1): About paints and hit-tests above it.
        view.update_in(cx, |app, window, cx| app.run_command("palette.toggle", window, cx));
        cx.run_until_parked();
        let palette_focus =
            cx.update(|window, cx| window.focused(cx)).expect("Palette input focused");
        view.update_in(cx, |app, window, cx| app.run_command("about", window, cx));
        cx.run_until_parked();
        if cfg!(debug_assertions) {
            let close = cx.debug_bounds("about-close").expect("About Close is drawn").center();
            cx.simulate_click(close, gpui_kit::Modifiers::default());
        } else {
            cx.simulate_keystrokes("escape");
        }
        cx.run_until_parked();
        cx.update(|window, cx| {
            let app = view.read(cx);
            assert!(app.about.is_none(), "About closed");
            assert!(app.palette.is_some(), "Palette stayed open underneath");
            assert!(palette_focus.is_focused(window), "Palette input regained focus");
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        // 3. Find in Files (deferred priority 1): About paints and hit-tests above it.
        view.update_in(cx, |app, window, cx| app.run_command("find-in-files", window, cx));
        cx.run_until_parked();
        let find_focus = cx.update(|window, cx| window.focused(cx)).expect("Find input focused");
        view.update_in(cx, |app, window, cx| app.run_command("about", window, cx));
        cx.run_until_parked();
        if cfg!(debug_assertions) {
            let close = cx.debug_bounds("about-close").expect("About Close is drawn").center();
            cx.simulate_click(close, gpui_kit::Modifiers::default());
        } else {
            cx.simulate_keystrokes("escape");
        }
        cx.run_until_parked();
        cx.update(|window, cx| {
            let app = view.read(cx);
            assert!(app.about.is_none(), "About closed");
            assert!(app.find.is_some(), "Find stayed open underneath");
            assert!(find_focus.is_focused(window), "Find input regained focus");
        });
    }

    #[gpui_kit::test]
    fn new_worktree_dialog_copies_worktreeinclude_and_respects_repo_setting(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let wt_root = scratch.config.parent().unwrap().join("worktrees");
        view.update(cx, |app, cx| {
            app.change_config(|c| c.worktree_root = wt_root.to_string_lossy().into_owned(), cx);
        });
        // Wait for config save to finish updating the manager.
        eventually(cx, "config saved", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).saving_config)
        });

        std::fs::write(scratch.repo.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(scratch.repo.join(".worktreeinclude"), ".env\n").unwrap();
        crate::app_view::test_support::git(
            &scratch.repo,
            &["add", ".gitignore", ".worktreeinclude"],
        );
        crate::app_view::test_support::git(&scratch.repo, &["commit", "-q", "-m", "include"]);
        std::fs::write(scratch.repo.join(".env"), "HELLO=1\n").unwrap();

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        view.update_in(cx, |app, window, cx| app.open_new_worktree(&repo.id, window, cx));
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::New { name, .. }, .. }) = &app.dialog else {
                panic!("new worktree dialog expected");
            };
            name.update(cx, |input, cx| input.set_value("wt-with-env", window, cx));
            app.submit_dialog(window, cx);
        });
        eventually(cx, "worktree created with .worktreeinclude", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.is_none()
                    && app.selected.as_deref().is_some_and(|p| p.ends_with("wt-with-env"))
            })
        });
        let created_path = view.read_with(cx, |app, cx| {
            assert_eq!(
                app.notice
                    .clone_text()
                    .or_else(|| app.core.read(cx).notice.clone_text())
                    .as_deref(),
                Some("Copied 1 file from .worktreeinclude")
            );
            app.selected.clone().unwrap()
        });
        assert_eq!(
            std::fs::read_to_string(std::path::Path::new(&created_path).join(".env")).unwrap(),
            "HELLO=1\n"
        );

        // Turn off `.worktreeinclude` in Repository Settings and verify next worktree skips it.
        view.update_in(cx, |app, window, cx| app.open_repo_settings(repo.clone(), window, cx));
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::RepoSettings { draft, .. }, .. }) =
                &mut app.dialog
            {
                draft.disable_worktree_include = Some(true);
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "repo settings saved", |cx| {
            view.read_with(cx, |app, cx| {
                app.dialog.is_none()
                    && app
                        .core
                        .read(cx)
                        .repo_settings
                        .get(&repo.path)
                        .is_some_and(|s| s.disable_worktree_include == Some(true))
            })
        });

        view.update_in(cx, |app, window, cx| app.open_new_worktree(&repo.id, window, cx));
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::New { name, .. }, .. }) = &app.dialog else {
                panic!("new worktree dialog expected");
            };
            name.update(cx, |input, cx| input.set_value("wt-no-env", window, cx));
            app.submit_dialog(window, cx);
        });
        eventually(cx, "second worktree created without .worktreeinclude", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.is_none()
                    && app.selected.as_deref().is_some_and(|p| p.ends_with("wt-no-env"))
            })
        });
        let second_path = view.read_with(cx, |app, _| app.selected.clone().unwrap());
        assert!(!std::path::Path::new(&second_path).join(".env").exists());
    }

    #[gpui_kit::test]
    fn new_worktree_dialog_creates_from_issue_and_pr_with_picker_and_prefill(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt;

        let (scratch, view, cx) = app_on_repo(cx);
        let root = scratch.config.parent().unwrap().to_path_buf();
        let wt_root = root.join("worktrees");
        let bare = root.join("origin.git");

        // Set up `.worktreeinclude` and bare origin with a PR head ref (`refs/pull/7/head`).
        std::fs::write(scratch.repo.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(scratch.repo.join(".worktreeinclude"), ".env\n").unwrap();
        crate::app_view::test_support::git(
            &scratch.repo,
            &["add", ".gitignore", ".worktreeinclude"],
        );
        crate::app_view::test_support::git(&scratch.repo, &["commit", "-q", "-m", "include"]);
        std::fs::write(scratch.repo.join(".env"), "API=ok\n").unwrap();

        crate::app_view::test_support::git(
            &root,
            &["init", "-q", "--bare", "-b", "main", &bare.to_string_lossy()],
        );
        crate::app_view::test_support::git(
            &scratch.repo,
            &["remote", "add", "origin", &bare.to_string_lossy()],
        );
        crate::app_view::test_support::git(&scratch.repo, &["push", "-q", "-u", "origin", "main"]);
        crate::app_view::test_support::git(&scratch.repo, &["checkout", "-q", "-b", "pr-7-head"]);
        std::fs::write(scratch.repo.join("pr-only.txt"), "pr\n").unwrap();
        crate::app_view::test_support::git(&scratch.repo, &["add", "pr-only.txt"]);
        crate::app_view::test_support::git(&scratch.repo, &["commit", "-q", "-m", "pr commit"]);
        let pr_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&scratch.repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        crate::app_view::test_support::git(
            &scratch.repo,
            &["push", "-q", "origin", "HEAD:refs/pull/7/head"],
        );
        crate::app_view::test_support::git(&scratch.repo, &["checkout", "-q", "main"]);
        crate::app_view::test_support::git(
            &scratch.repo,
            &["remote", "set-url", "origin", "https://github.com/owner/repo.git"],
        );

        // Stand-in `git` wrapper that redirects only `fetch` to our local bare
        // origin so `git remote get-url origin` keeps the GitHub URL.
        let real_git = tempest_core::config::PathResolver::default().resolve("git", None).unwrap();
        let git_shim = root.join("git-shim");
        std::fs::write(
            &git_shim,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"fetch\" ]; then\n  exec '{}' -c 'url.{}.insteadOf=https://github.com/owner/repo.git' \"$@\"\nelse\n  exec '{}' \"$@\"\nfi\n",
                real_git.display(),
                bare.display(),
                real_git.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&git_shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Stand-in `gh` returning open issues, issue #42 details, and PR #7 metadata.
        let gh = root.join("gh");
        std::fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
if [ "$1" = "issue" ] && [ "$2" = "list" ]; then
  echo '[{{"number":42,"title":"Fix login timeout","url":"https://github.com/owner/repo/issues/42","author":{{"login":"alice"}},"labels":[{{"name":"bug"}}],"updatedAt":"2026-12-03T10:00:00Z"}}]'
  exit 0
fi
if [ "$1" = "issue" ] && [ "$2" = "view" ]; then
  echo '{{"number":42,"title":"Fix login timeout","body":"Times out after 5s","url":"https://github.com/owner/repo/issues/42","state":"OPEN","author":{{"login":"alice"}},"labels":[{{"name":"bug"}}]}}'
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  echo '{{"title":"Add health check","headRefName":"pr-7-head","headRefOid":"{pr_oid}","url":"https://github.com/owner/repo/pull/7","isCrossRepository":false,"state":"OPEN","isDraft":false}}'
  exit 0
fi
exit 1
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        view.update(cx, |app, cx| {
            app.change_config(
                |c| {
                    c.worktree_root = wt_root.to_string_lossy().into_owned();
                    c.git_path = Some(git_shim.to_string_lossy().into_owned());
                    c.gh_path = Some(gh.to_string_lossy().into_owned());
                },
                cx,
            );
        });
        eventually(cx, "config saved", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).saving_config)
        });

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // 1. From Issue: open dialog, switch to Issue mode, wait for picker, pick #42, create.
        view.update_in(cx, |app, window, cx| {
            app.open_new_worktree(&repo.id, window, cx);
            app.set_new_worktree_mode(NewWorktreeMode::Issue, window, cx);
        });
        eventually(cx, "open issues loaded in picker", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState {
                        dialog: Dialog::New {
                            from: NewWorktreeFrom { issues: IssuePickerState::Ready(list), .. },
                            ..
                        },
                        ..
                    }) if list.len() == 1 && list[0].number == 42
                )
            })
        });
        if cfg!(debug_assertions) {
            let row = cx
                .debug_bounds("issue-picker-row-42")
                .expect("issue picker row #42 is drawn")
                .center();
            cx.simulate_click(row, gpui_kit::Modifiers::default());
            cx.run_until_parked();
        } else {
            view.update_in(cx, |app, window, cx| {
                let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                    panic!();
                };
                from.source_ref.update(cx, |input, cx| input.set_value("#42", window, cx));
            });
        }
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                panic!();
            };
            assert_eq!(from.source_ref.read(cx).value().as_ref(), "#42");
            assert!(!from.start_agent, "defaults off when defaultPaneKind is shell");
            app.submit_dialog(window, cx);
        });
        eventually(cx, "issue worktree created and selected", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.is_none()
                    && app
                        .selected
                        .as_deref()
                        .is_some_and(|p| p.ends_with("issue-42-fix-login-timeout"))
            })
        });
        let issue_wt = view.read_with(cx, |app, cx| {
            let path = app.selected.clone().unwrap();
            let core = app.core.read(cx);
            let linked = core.issue_links.get(&path).expect("issue link remembered");
            assert_eq!(linked.number, 42);
            assert_eq!(linked.title, "Fix login timeout");
            assert_eq!(
                app.notice.clone_text().or_else(|| core.notice.clone_text()).as_deref(),
                Some("Copied 1 file from .worktreeinclude")
            );
            path
        });
        assert_eq!(
            std::fs::read_to_string(std::path::Path::new(&issue_wt).join(".env")).unwrap(),
            "API=ok\n"
        );

        // Open PR dialog prefills "Closes #42".
        view.update_in(cx, |app, window, cx| app.open_pr_dialog(false, window, cx));
        eventually(cx, "Open PR body prefilled with Closes #42", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(
                    &app.dialog,
                    Some(DialogState { dialog: Dialog::OpenPr { body, .. }, .. })
                    if body.read(cx).value().contains("Closes #42")
                )
            })
        });
        view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));

        // 2. From PR: open dialog, switch to PR mode, enter "7", submit -> reuses checkout path.
        view.update_in(cx, |app, window, cx| {
            app.open_new_worktree(&repo.id, window, cx);
            app.set_new_worktree_mode(NewWorktreeMode::Pr, window, cx);
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                panic!();
            };
            from.source_ref.update(cx, |input, cx| input.set_value("7", window, cx));
            app.submit_dialog(window, cx);
        });
        eventually(cx, "PR worktree checked out and selected", |cx| {
            view.read_with(cx, |app, _| {
                app.selected.as_deref().is_some_and(|p| p.ends_with("pr-7-add-health-check"))
            })
        });
        let (pr_wt, pr_wt_id) = view.read_with(cx, |app, cx| {
            let path = app.selected.clone().unwrap();
            let core = app.core.read(cx);
            assert_eq!(
                app.notice.clone_text().or_else(|| core.notice.clone_text()).as_deref(),
                Some("Copied 1 file from .worktreeinclude")
            );
            assert_eq!(
                core.session.as_ref().and_then(|s| s.pr_state(&path)),
                None,
                "review PR checkout must not be stored as a pushable OpenPrState"
            );
            let sidebar_prs = core.sidebar_open_prs(&path);
            assert_eq!(sidebar_prs.len(), 1, "PR checkout must show sidebar PR indicator");
            assert_eq!(sidebar_prs[0].number, 7);
            assert_eq!(sidebar_prs[0].title, "Add health check");
            assert_eq!(sidebar_prs[0].url, "https://github.com/owner/repo/pull/7");
            assert!(!sidebar_prs[0].is_draft);
            let id = core
                .worktrees
                .values()
                .flatten()
                .find(|w| w.path == path)
                .expect("PR worktree listed")
                .id
                .clone();
            (path, id)
        });
        cx.run_until_parked();
        let pr_badge_sel: &'static str = format!("worktree-pr-{pr_wt_id}").leak();
        assert!(
            cx.debug_bounds(pr_badge_sel).is_some(),
            "PR checkout worktree must render the #7 PR badge in the left sidebar"
        );
        assert!(std::path::Path::new(&pr_wt).join("pr-only.txt").exists());
        assert_eq!(
            std::fs::read_to_string(std::path::Path::new(&pr_wt).join(".env")).unwrap(),
            "API=ok\n"
        );

        // 3. From Issue with "Start agent with issue prompt" launches the chosen stand-in agent.
        let captured = root.join("standin-claude-args.txt");
        let standin = root.join("standin-claude.sh");
        std::fs::write(
            &standin,
            // Written whole, then moved in place: the test reads it once it exists.
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.part' && mv '{0}.part' '{0}'\n",
                captured.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&standin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Second issue #43 so its worktree name doesn't collide with #42.
        std::fs::write(
            &gh,
            r#"#!/bin/sh
if [ "$1" = "issue" ] && [ "$2" = "list" ]; then
  echo '[]'
  exit 0
fi
if [ "$1" = "issue" ] && [ "$2" = "view" ]; then
  echo '{"number":43,"title":"Add retry logic","body":"Retry transient errors","url":"https://github.com/owner/repo/issues/43","state":"OPEN","author":{"login":"bob"},"labels":[]}'
  exit 0
fi
exit 1
"#,
        )
        .unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.config.claude_path = Some(standin.to_string_lossy().into_owned());
                cx.notify();
            });
            cx.notify();
        });
        view.update_in(cx, |app, window, cx| {
            app.open_new_worktree(&repo.id, window, cx);
            app.set_new_worktree_mode(NewWorktreeMode::Issue, window, cx);
            if let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog {
                from.start_agent = true;
                from.agent_kind = tempest_core::types::PaneTabKind::Claude;
                from.source_ref.update(cx, |input, cx| input.set_value("#43", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "issue #43 worktree created and stand-in agent received prompt", |cx| {
            captured.exists()
                && view.read_with(cx, |app, _| {
                    app.selected.as_deref().is_some_and(|p| p.ends_with("issue-43-add-retry-logic"))
                })
        });
        let args_text = std::fs::read_to_string(&captured).unwrap();
        assert!(args_text.contains("GitHub issue owner/repo#43"), "{args_text}");
        assert!(args_text.contains("quoted issue content"), "{args_text}");
        assert!(args_text.contains("> Retry transient errors"), "{args_text}");
    }

    #[gpui_kit::test]
    fn new_worktree_dialog_creates_from_linear_issue_and_starts_agent(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;

        let (scratch, view, cx) = app_on_repo(cx);
        let root = scratch.config.parent().unwrap().to_path_buf();
        let wt_root = root.join("worktrees");

        // A stand-in Linear with one open issue, signed in with a key.
        let linear = tempest_linear::fake::FakeLinear::start();
        linear.accept_api_key("lin_api_test");
        linear.add_issue(tempest_linear::fake::issue_json(
            "TEM-9",
            "New session from Linear Ticket",
            &format!("Add a new option.\n\n![shot]({}/a/b)", linear.endpoints.files),
            "matt/tem-9-new-session",
        ));
        // Shown as TEM-9 too.
        let twin = "TEM-\x1b[31m9";
        linear.add_issue(tempest_linear::fake::issue_json(twin, "Another", "Not this", "matt/x"));
        linear.add_file("/files/a/b", b"\x89PNG\r\n\x1a\n");
        let store =
            tempest_linear::credentials::MemoryStore::with(tempest_linear::credentials::Saved {
                credentials: tempest_linear::Credentials::ApiKey { key: "lin_api_test".into() },
                account: None,
            });
        let auth = tempest_linear::Auth::new(std::sync::Arc::new(store), linear.endpoints.clone());

        let captured = root.join("standin-claude-args.txt");
        let standin = root.join("standin-claude.sh");
        std::fs::write(
            &standin,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}.part' && mv '{0}.part' '{0}'\n",
                captured.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&standin, std::fs::Permissions::from_mode(0o755)).unwrap();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.trackers.linear = tempest_linear::LinearIssueProvider::new(
                    tempest_linear::LinearClient::new(auth),
                );
            });
            app.change_config(
                |c| {
                    c.worktree_root = wt_root.to_string_lossy().into_owned();
                    c.claude_path = Some(standin.to_string_lossy().into_owned());
                },
                cx,
            );
        });
        eventually(cx, "config saved", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).saving_config)
        });
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        view.update_in(cx, |app, window, cx| {
            app.open_new_worktree(&repo.id, window, cx);
            app.set_new_worktree_mode(NewWorktreeMode::Tracker(IssueTracker::Linear), window, cx);
        });
        eventually(cx, "open Linear issues loaded in picker", |cx| {
            view.read_with(cx, |app, _| {
                let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                    return false;
                };
                matches!(
                    &from.tracker_issues.linear,
                    IssuePickerState::Ready(list)
                        if list.len() == 2 && list.iter().all(|issue| issue.label() == "TEM-9")
                )
            })
        });
        if cfg!(debug_assertions) {
            let other: &'static str = format!("issue-picker-row-{twin}").leak();
            let row = cx.debug_bounds(other).expect("the other row is drawn").center();
            cx.simulate_click(row, gpui_kit::Modifiers::default());
            cx.run_until_parked();
            view.read_with(cx, |app, cx| {
                let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                    panic!();
                };
                assert_ne!(from.source_ref.read(cx).value().as_ref(), "TEM-9");
                from.source_ref.clone()
            })
            .update_in(cx, |input, window, cx| input.set_value("", window, cx));
            cx.run_until_parked();
            let row = cx
                .debug_bounds("issue-picker-row-TEM-9")
                .expect("Linear picker row TEM-9 is drawn")
                .center();
            cx.simulate_click(row, gpui_kit::Modifiers::default());
            cx.run_until_parked();
        } else {
            view.update_in(cx, |app, window, cx| {
                let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &app.dialog else {
                    panic!();
                };
                from.source_ref.update(cx, |input, cx| input.set_value("TEM-9", window, cx));
            });
        }

        // A GitHub reference is turned away in From Linear.
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog else {
                panic!();
            };
            assert_eq!(from.source_ref.read(cx).value().as_ref(), "TEM-9");
            from.source_ref.update(cx, |input, cx| input.set_value("#42", window, cx));
            app.submit_dialog(window, cx);
            assert_eq!(
                app.dialog.as_ref().and_then(|state| state.error.as_deref()),
                Some("That looks like a GitHub issue — switch to From Issue.")
            );
        });

        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog {
                from.start_agent = true;
                from.agent_kind = tempest_core::types::PaneTabKind::Claude;
                from.source_ref.update(cx, |input, cx| input.set_value("TEM-9", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "Linear worktree created and stand-in agent received prompt", |cx| {
            captured.exists()
                && view.read_with(cx, |app, _| {
                    app.selected
                        .as_deref()
                        .is_some_and(|p| p.ends_with("tem-9-new-session-from-linear-ticket"))
                })
        });
        view.read_with(cx, |app, cx| {
            let path = app.selected.clone().unwrap();
            let linked =
                app.core.read(cx).issue_links.get(&path).cloned().expect("link remembered");
            assert_eq!(linked.label(), "TEM-9");
            let head = std::process::Command::new("git")
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .current_dir(&path)
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "matt/tem-9-new-session");
        });
        let args_text = std::fs::read_to_string(&captured).unwrap();
        assert!(args_text.contains("Linear issue TEM-9"), "{args_text}");
        assert!(args_text.contains("> Add a new option."), "{args_text}");
        assert!(
            args_text.contains(
                "tem-9-new-session-from-linear-ticket/.tempest/issue-images/image-1.png (shot, "
            ),
            "{args_text}"
        );
        assert_eq!(linear.issue_state("TEM-9").as_deref(), Some("In Progress"));
    }

    #[gpui_kit::test]
    fn from_issue_unchecked_start_agent_does_not_launch_default_agent_and_dismissed_dialog_does_not_steal_selection(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt;

        let (scratch, view, cx) = app_on_repo(cx);
        let root = scratch.config.parent().unwrap().to_path_buf();
        let wt_root = root.join("worktrees");

        crate::app_view::test_support::git(
            &scratch.repo,
            &["remote", "add", "origin", "https://github.com/owner/repo.git"],
        );

        let agent_ran = root.join("claude-ran");
        let standin = root.join("standin-claude.sh");
        std::fs::write(&standin, format!("#!/bin/sh\ntouch '{}'\n", agent_ran.display())).unwrap();
        std::fs::set_permissions(&standin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let gate = root.join("gh-gate");
        let gh = root.join("gh");
        std::fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
if [ "$1" = "issue" ] && [ "$2" = "list" ]; then
  echo '[]'
  exit 0
fi
if [ "$1" = "issue" ] && [ "$2" = "view" ]; then
  if [ "$3" = "50" ]; then
    echo '{{"number":50,"title":"No agent please","body":"Just shell","url":"https://github.com/owner/repo/issues/50","state":"OPEN","author":{{"login":"alice"}},"labels":[]}}'
    exit 0
  fi
  if [ "$3" = "51" ]; then
    i=0
    while [ ! -f '{gate}' ] && [ "$i" -lt 250 ]; do sleep 0.02; i=$((i + 1)); done
    echo '{{"number":51,"title":"Slow issue","body":"Delayed","url":"https://github.com/owner/repo/issues/51","state":"OPEN","author":{{"login":"alice"}},"labels":[]}}'
    exit 0
  fi
fi
exit 1
"#,
                gate = gate.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        view.update(cx, |app, cx| {
            app.change_config(
                |c| {
                    c.worktree_root = wt_root.to_string_lossy().into_owned();
                    c.gh_path = Some(gh.to_string_lossy().into_owned());
                    c.claude_path = Some(standin.to_string_lossy().into_owned());
                    c.default_pane_kind = Some(tempest_core::types::PaneTabKind::Claude);
                },
                cx,
            );
        });
        eventually(cx, "config saved", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).saving_config)
        });

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // 1. Default pane kind is Claude, but user explicitly unchecks "Start agent".
        view.update_in(cx, |app, window, cx| {
            app.open_new_worktree(&repo.id, window, cx);
            app.set_new_worktree_mode(NewWorktreeMode::Issue, window, cx);
            if let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog {
                assert!(from.start_agent, "defaults on when defaultPaneKind is Claude");
                from.start_agent = false;
                from.source_ref.update(cx, |input, cx| input.set_value("#50", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        eventually(cx, "issue #50 created and selected", |cx| {
            view.read_with(cx, |app, _| {
                app.dialog.is_none()
                    && app
                        .selected
                        .as_deref()
                        .is_some_and(|p| p.ends_with("issue-50-no-agent-please"))
            })
        });
        view.read_with(cx, |app, cx| {
            let pane = app.current_pane(cx).expect("current pane");
            assert_eq!(pane.tabs.len(), 1);
            assert_eq!(
                pane.tabs[0].kind,
                tempest_core::types::PaneTabKind::Shell,
                "unchecking start_agent must open a shell instead of default Claude"
            );
        });
        assert!(!agent_ran.exists(), "stand-in claude must not have launched");

        // 2. Submit slow issue #51, then dismiss the dialog via Escape before
        //    `gh` finishes. Selection must stay on issue #50 even after #51 finishes.
        let stayed_on = view.read_with(cx, |app, _| app.selected.clone().unwrap());
        view.update_in(cx, |app, window, cx| {
            app.open_new_worktree(&repo.id, window, cx);
            app.set_new_worktree_mode(NewWorktreeMode::Issue, window, cx);
            if let Some(DialogState { dialog: Dialog::New { from, .. }, .. }) = &mut app.dialog {
                from.start_agent = false;
                from.source_ref.update(cx, |input, cx| input.set_value("#51", window, cx));
            }
            app.submit_dialog(window, cx);
        });
        // Dismiss dialog while `gh` is blocked on `gate` (use close_dialog
        // directly because simulate_keystrokes calls run_until_parked, which
        // would wait for the gated background `gh` process).
        view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
        view.read_with(cx, |app, _| assert!(app.dialog.is_none(), "dialog dismissed"));

        // Unblock `gh` and wait for worktree #51 to appear in the sidebar list.
        std::fs::write(&gate, "go").unwrap();
        eventually(cx, "issue #51 added in background without stealing selection", |cx| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .worktrees
                    .get(&repo.id)
                    .is_some_and(|list| list.iter().any(|w| w.name == "issue-51-slow-issue"))
            })
        });
        view.read_with(cx, |app, _| {
            assert_eq!(
                app.selected.as_deref(),
                Some(stayed_on.as_str()),
                "dismissed dialog must not steal selection when background creation finishes"
            );
        });
    }

    /// Stand-ins for `gh`, which writes down what it is asked and creates
    /// `me/new`, and for `git`, which clones `me/app` and `me/new` from the
    /// scratch repository while there is no file `offline`. No test here may
    /// reach GitHub.
    struct FakeGithub {
        root: PathBuf,
    }

    impl FakeGithub {
        fn install(scratch: &Scratch, view: &Entity<AppView>, cx: &mut VisualTestContext) -> Self {
            let root = scratch.repo.parent().unwrap().to_owned();
            let real = tempest_core::config::PathResolver::default().resolve("git", None).unwrap();
            let gh = script(
                &root.join("gh"),
                &format!(
                    r#"echo "$*" >> '{root}/gh.log'
case "$1 $2" in
"api --hostname"*) echo '[{{"full_name":"me/app","description":"An app","private":true}},{{"full_name":"org/lib","description":null,"private":false}}]' ;;
"repo create") [ -e '{root}/quiet' ] || echo https://github.com/me/new ;;
*) exit 1 ;;
esac"#,
                    root = root.display()
                ),
            );
            let git = script(
                &root.join("git"),
                &format!(
                    r#"if [ "$1" = clone ] && [ -e '{root}/offline' ]; then echo 'no network' >&2; exit 128; fi
if [ "$1" = clone ] && [ -e '{root}/hollow' ]; then exec mkdir "$4"; fi
exec '{real}' -c 'url.{repo}.insteadOf=https://github.com/me/app.git' -c 'url.{repo}.insteadOf=https://github.com/me/app.git?token=s3cret' -c 'url.{repo}.insteadOf=https://github.com/me/new.git' "$@""#,
                    root = root.display(),
                    real = real.display(),
                    repo = scratch.repo.display(),
                ),
            );
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.config.gh_path = Some(gh);
                    core.config.git_path = Some(git);
                });
            });
            FakeGithub { root }
        }

        /// The repositories `gh` was asked to create, as it was asked.
        fn created(&self) -> Vec<String> {
            let log = std::fs::read_to_string(self.root.join("gh.log")).unwrap_or_default();
            log.lines().filter(|line| line.starts_with("repo create")).map(str::to_owned).collect()
        }
    }

    fn script(path: &Path, body: &str) -> String {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("no {selector}"));
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
    }

    /// Return, let go too: that is when a button is pressed.
    fn press_return(cx: &mut VisualTestContext) {
        let keystroke = Keystroke::parse("enter").unwrap();
        cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(KeyUpEvent { keystroke });
        cx.run_until_parked();
    }

    /// The first field of the open dialog, and where the clone goes.
    fn fields(app: &AppView) -> (Entity<InputState>, Entity<InputState>) {
        match app.dialog.as_ref().map(|state| &state.dialog) {
            Some(
                Dialog::Clone { url: first, to, .. } | Dialog::CreateRepo { name: first, to, .. },
            ) => (first.clone(), to.path.clone()),
            _ => panic!("the dialog is not open"),
        }
    }

    fn fill(view: &Entity<AppView>, cx: &mut VisualTestContext, first: &str, path: &Path) {
        let (first, path) = (first.to_owned(), path.to_string_lossy().into_owned());
        view.update_in(cx, |app, window, cx| {
            let (input, to) = fields(app);
            input.update(cx, |input, cx| input.set_value(first, window, cx));
            to.update(cx, |input, cx| input.set_value(path, window, cx));
        });
        cx.run_until_parked();
    }

    /// Wait until the clone at `target` is listed, and in front.
    fn is_gone_to(view: &Entity<AppView>, cx: &mut VisualTestContext, target: &Path) {
        eventually(cx, "the clone is among the repositories", |cx| {
            view.read_with(cx, |app, cx| app.dialog.is_none() && app.core.read(cx).repos.len() == 2)
        });
        assert!(target.join(".git").exists());
        let selected = view.read_with(cx, |app, _| PathBuf::from(app.selected.clone().unwrap()));
        assert_eq!(selected.canonicalize().unwrap(), target.canonicalize().unwrap());
    }

    #[gpui_kit::test]
    fn add_repository_offers_to_clone_or_create_one(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let _fake = FakeGithub::install(&scratch, &view, cx);
        // The first is the folder picker, which is the system's own.
        for (downs, title) in [(2, "clone"), (3, "create")] {
            click(cx, "sidebar-add-repo");
            for _ in 0..downs {
                cx.simulate_keystrokes("down");
            }
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            view.update_in(cx, |app, window, cx| {
                let opened = match app.dialog.as_ref().map(|state| &state.dialog) {
                    Some(Dialog::Clone { .. }) => "clone",
                    Some(Dialog::CreateRepo { .. }) => "create",
                    _ => "neither",
                };
                assert_eq!(opened, title);
                app.close_dialog(window, cx);
            });
        }
    }

    #[gpui_kit::test]
    fn a_repository_is_cloned_by_its_address_and_gone_to(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let target = fake.root.join("clones/copy");
        view.update_in(cx, |app, window, cx| app.run_command("clone-repo", window, cx));
        // Without an address nothing is tried.
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        view.read_with(cx, |app, _| assert!(app.dialog.as_ref().unwrap().error.is_some()));
        // One that was here before, whose settings outlived its removal.
        let path = fake.root.canonicalize().unwrap().join("clones/copy");
        let path = path.to_string_lossy().into_owned();
        view.read_with(cx, |app, cx| {
            let mode = tempest_core::config::AutomaticHostsMode::ThisMac;
            let settings = RepoSettings {
                automatic_hosts: Some(AutomaticHosts { mode, hosts: Vec::new() }),
                ..Default::default()
            };
            let manager = app.core.read(cx).manager.clone().unwrap();
            manager.lock().save_repo_settings(&path, &settings).unwrap();
        });
        fill(&view, cx, &scratch.repo.to_string_lossy(), &target);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        is_gone_to(&view, cx, &target);
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.repos.iter().any(|repo| repo.path == path));
            assert!(!core.automatic_hosts(&path).allows("box"), "its settings apply at once");
        });
    }

    #[gpui_kit::test]
    fn one_of_the_users_repositories_on_github_is_picked_and_cloned(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let clones = fake.root.join("clones");
        std::fs::create_dir(&clones).unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("clone-repo", window, cx));
        eventually(cx, "the repositories are listed", |cx| {
            cx.debug_bounds("clone-github-repo-org/lib").is_some()
        });
        click(cx, "clone-github-repo-me/app");
        assert!(cx.debug_bounds("clone-github-repo-org/lib").is_none(), "the list is narrowed");
        let picked = view.read_with(cx, |app, cx| fields(app).0.read(cx).value().to_string());
        assert_eq!(picked, "me/app");
        // Into a folder that is there, under its own name.
        fill(&view, cx, &picked, &clones);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        is_gone_to(&view, cx, &clones.join("app"));
        assert!(fake.created().is_empty());
    }

    #[gpui_kit::test]
    fn a_repository_is_created_on_github_and_cloned(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let target = fake.root.join("clones/new");
        view.update_in(cx, |app, window, cx| app.run_command("create-repo", window, cx));
        let is_private = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, _| match app.dialog.as_ref().map(|state| &state.dialog) {
                Some(Dialog::CreateRepo { private, .. }) => *private,
                _ => panic!("the dialog is not open"),
            })
        };
        assert!(is_private(cx), "private until the user says otherwise");

        // Neither a name GitHub would change nor a place that is taken gets
        // as far as GitHub.
        for (name, path) in [("my app", &target), ("new", &scratch.repo.join("notes.txt"))] {
            fill(&view, cx, name, path);
            view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
            eventually(cx, "it is refused", |cx| {
                view.read_with(cx, |app, _| {
                    app.dialog.as_ref().is_some_and(|state| !state.busy && state.error.is_some())
                })
            });
        }
        assert!(fake.created().is_empty());

        // Return on a button is the button's.
        fill(&view, cx, "new", &target);
        view.update_in(cx, |app, window, cx| {
            fields(app).0.update(cx, |input, cx| input.focus(window, cx));
        });
        cx.simulate_keystrokes("tab tab");
        press_return(cx);
        cx.run_until_parked();
        assert!(fake.created().is_empty());
        assert!(!is_private(cx), "Return on Public chooses it");

        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        is_gone_to(&view, cx, &target);
        assert_eq!(fake.created(), ["repo create new --public --add-readme"]);
    }

    #[gpui_kit::test]
    fn a_repository_that_was_created_but_not_cloned_is_not_created_again(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let target = fake.root.join("clones/new");
        std::fs::write(fake.root.join("offline"), "").unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("create-repo", window, cx));
        fill(&view, cx, "new", &target);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "it asks to clone it instead", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    &app.dialog,
                    Some(DialogState { dialog: Dialog::Clone { .. }, error: Some(_), .. })
                )
            })
        });
        view.read_with(cx, |app, cx| {
            let error = app.dialog.as_ref().unwrap().error.clone().unwrap();
            assert!(error.starts_with("me/new is on GitHub now"), "{error}");
            assert!(error.contains("no network"), "{error}");
            let (address, path) = fields(app);
            assert_eq!(address.read(cx).value(), "me/new");
            assert_eq!(path.read(cx).value(), target.to_string_lossy().as_ref());
        });
        std::fs::remove_file(fake.root.join("offline")).unwrap();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        is_gone_to(&view, cx, &target);
        assert_eq!(fake.created(), ["repo create new --private --add-readme"]);
    }

    #[gpui_kit::test]
    fn a_repository_created_no_one_says_where_is_not_created_again(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let target = fake.root.join("clones/new");
        std::fs::write(fake.root.join("quiet"), "").unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("create-repo", window, cx));
        fill(&view, cx, "app", &target);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "it asks to choose it instead", |cx| {
            cx.debug_bounds("clone-github-repo-me/app").is_some()
        });
        view.read_with(cx, |app, cx| {
            let error = app.dialog.as_ref().unwrap().error.clone().unwrap();
            assert!(error.starts_with("app is on GitHub now"), "{error}");
            let (address, path) = fields(app);
            assert_eq!(address.read(cx).value(), "");
            assert_eq!(path.read(cx).value(), target.to_string_lossy().as_ref());
        });
        click(cx, "clone-github-repo-me/app");
        press_return(cx);
        is_gone_to(&view, cx, &target);
        assert_eq!(fake.created(), ["repo create app --private --add-readme"]);
    }

    #[gpui_kit::test]
    fn a_token_in_an_address_is_not_in_what_is_said_of_its_clone(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let clones = fake.root.join("clones");
        std::fs::create_dir(&clones).unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("clone-repo", window, cx));
        fill(&view, cx, "https://github.com/me/app.git?token=s3cret", &clones);
        view.update_in(cx, |app, window, cx| {
            app.submit_dialog(window, cx);
            app.close_dialog(window, cx);
        });
        eventually(cx, "a notice says how it went", |cx| {
            view.read_with(cx, |app, cx| app.core.read(cx).notice.is_some())
        });
        view.read_with(cx, |app, cx| {
            assert_eq!(app.core.read(cx).notice.clone_text().as_deref(), Some("Added app"));
        });
        assert!(clones.join("app/.git").exists());
    }

    #[gpui_kit::test]
    fn a_repository_that_was_created_but_not_added_is_said_to_be_there(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let target = fake.root.join("clones/new");
        // What is cloned is no repository, so it cannot be added.
        std::fs::write(fake.root.join("hollow"), "").unwrap();
        view.update_in(cx, |app, window, cx| app.run_command("create-repo", window, cx));
        fill(&view, cx, "new", &target);
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        // Nothing is left to press: that would make another.
        eventually(cx, "the dialog is put away", |cx| {
            view.read_with(cx, |app, _| app.dialog.is_none())
        });
        view.read_with(cx, |app, cx| {
            let said = app.core.read(cx).notice.clone_text().unwrap();
            assert!(said.starts_with("me/new is on GitHub now"), "{said}");
            assert!(said.contains(&format!("cloned to {}", target.display())), "{said}");
            assert_eq!(app.core.read(cx).repos.len(), 1);
        });
    }

    #[gpui_kit::test]
    fn a_dialog_put_away_while_it_works_leaves_what_is_in_front_alone(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let start = |cx: &mut VisualTestContext, folder: &str| {
            view.update_in(cx, |app, window, cx| app.run_command("create-repo", window, cx));
            fill(&view, cx, "new", &fake.root.join(folder));
            view.update_in(cx, |app, window, cx| {
                app.submit_dialog(window, cx);
                app.close_dialog(window, cx);
                app.run_command("create-repo", window, cx);
            });
        };
        let said = |cx: &mut VisualTestContext, text: &str| {
            eventually(cx, text, |cx| {
                view.read_with(cx, |app, cx| {
                    app.core.read(cx).notice.clone_text().is_some_and(|said| said.contains(text))
                })
            });
            view.read_with(cx, |app, _| {
                let state = app.dialog.as_ref().expect("the other dialog is still open");
                assert!(state.error.is_none());
                assert_eq!(app.selected.as_deref(), Some(scratch.worktree.as_str()));
            });
        };
        start(cx, "first");
        said(cx, "Added first");
        std::fs::write(fake.root.join("offline"), "").unwrap();
        start(cx, "second");
        said(cx, "me/new is on GitHub now, but was not added.");
    }

    #[gpui_kit::test]
    fn a_repository_on_github_is_picked_with_the_keyboard(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let target = fake.root.join("clones/app");
        view.update_in(cx, |app, window, cx| app.run_command("clone-repo", window, cx));
        eventually(cx, "the repositories are listed", |cx| {
            cx.debug_bounds("clone-github-repo-org/lib").is_some()
        });
        let typed = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, cx| fields(app).0.read(cx).value().to_string())
        };
        // Found by its description, which is no address.
        cx.simulate_input("an app");
        cx.simulate_keystrokes("down down up down");
        press_return(cx);
        assert_eq!(typed(cx), "me/app");
        view.read_with(cx, |app, _| {
            let state = app.dialog.as_ref().unwrap();
            assert!(!state.busy && state.error.is_none(), "Return only picked it");
        });

        // Return on what Tab goes to is for that, and clones nothing.
        fill(&view, cx, "me/app", &target);
        cx.simulate_keystrokes("tab tab tab");
        press_return(cx);
        view.read_with(cx, |app, _| {
            let state = app.dialog.as_ref().expect("the dialog is still open");
            assert!(!state.busy && !target.exists());
            let Dialog::Clone { to, .. } = &state.dialog else { panic!("another dialog") };
            assert!(to.with_jj, "Return ticked the checkbox");
        });
        // Off again: the stand-in is for git.
        press_return(cx);

        view.update_in(cx, |app, window, cx| {
            fields(app).0.update(cx, |input, cx| input.focus(window, cx));
        });
        press_return(cx);
        is_gone_to(&view, cx, &target);
    }

    #[gpui_kit::test]
    fn return_is_for_the_repository_chosen_last(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let at = |cx: &mut VisualTestContext| {
            view.read_with(cx, |app, _| match &app.dialog.as_ref().unwrap().dialog {
                Dialog::Clone { repos, .. } => repos.at.clone(),
                _ => panic!("another dialog"),
            })
        };
        view.update_in(cx, |app, window, cx| app.run_command("clone-repo", window, cx));
        eventually(cx, "the repositories are listed", |cx| {
            cx.debug_bounds("clone-github-repo-org/lib").is_some()
        });
        fill(&view, cx, "", &fake.root.join("clones/app"));
        // Typed after ↓: both still match what is typed.
        cx.simulate_keystrokes("down down");
        assert_eq!(at(cx).as_deref(), Some("org/lib"));
        cx.simulate_input("/");
        assert_eq!(at(cx), None);
        // Clicked after ↓.
        cx.simulate_keystrokes("down down");
        assert_eq!(at(cx).as_deref(), Some("org/lib"));
        click(cx, "clone-github-repo-me/app");
        assert_eq!(at(cx), None);
        press_return(cx);
        is_gone_to(&view, cx, &fake.root.join("clones/app"));
    }

    #[gpui_kit::test]
    fn what_is_being_cloned_cannot_be_changed(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        view.update_in(cx, |app, window, cx| app.run_command("clone-repo", window, cx));
        eventually(cx, "the repositories are listed", |cx| {
            cx.debug_bounds("clone-github-repo-org/lib").is_some()
        });
        fill(&view, cx, "", &fake.root.join("clones/app"));
        view.update(cx, |app, cx| {
            app.dialog.as_mut().unwrap().busy = true;
            cx.notify();
        });
        click(cx, "clone-github-repo-org/lib");
        cx.simulate_input("other");
        cx.simulate_keystrokes("down");
        press_return(cx);
        view.read_with(cx, |app, cx| assert_eq!(fields(app).0.read(cx).value(), ""));
    }

    #[gpui_kit::test]
    fn a_clone_is_listed_when_the_window_that_asked_is_gone(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let fake = FakeGithub::install(&scratch, &view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        view.update_in(cx, |app, window, cx| app.run_command("create-repo", window, cx));
        fill(&view, cx, "new", &fake.root.join("clones/new"));
        view.update_in(cx, |app, window, cx| {
            app.submit_dialog(window, cx);
            window.remove_window();
        });
        drop(view);
        eventually(cx, "the clone is among the repositories", |cx| {
            core.read_with(cx, |core, _| core.repos.len() == 2)
        });
        core.read_with(cx, |core, _| {
            assert_eq!(core.notice.clone_text().as_deref(), Some("Added new"));
        });
    }

    #[gpui_kit::test]
    fn the_repository_dialogs_fit_a_short_window(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let _fake = FakeGithub::install(&scratch, &view, cx);
        let size = gpui_kit::size(px(900.), px(280.));
        cx.simulate_resize(size);
        for command in ["clone-repo", "create-repo"] {
            view.update_in(cx, |app, window, cx| app.run_command(command, window, cx));
            if command == "clone-repo" {
                eventually(cx, "the repositories are listed", |cx| {
                    cx.debug_bounds("clone-github-repo-org/lib").is_some()
                });
            }
            cx.run_until_parked();
            let confirm = cx.debug_bounds("dialog-confirm").expect("the dialog is drawn");
            assert!(confirm.bottom() <= size.height, "{command}: {confirm:?}");
            // With room to spare it is lower down, as other dialogs are.
            cx.simulate_resize(gpui_kit::size(px(900.), px(900.)));
            cx.run_until_parked();
            let lower = cx.debug_bounds("dialog-confirm").unwrap();
            assert!(lower.bottom() > confirm.bottom() + px(96.), "{command}: {lower:?}");
            cx.simulate_resize(size);
            view.update_in(cx, |app, window, cx| app.close_dialog(window, cx));
        }
    }
}
