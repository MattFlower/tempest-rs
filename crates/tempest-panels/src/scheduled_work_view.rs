//! Scheduled Work view: list schedules with next run, last outcome, enable
//! toggle, Run Now, edit and delete; create/edit form with permission-mode
//! safety warnings; and run history with click-through to the worktree or
//! agent tab.
//!
//! All disk and launchd/systemd operations run on the background executor
//! (CLAUDE.md rule 1). When `live` is false (harness tests), a
//! [`NoopScheduler`] is used so tests never touch `~/Library/LaunchAgents`,
//! `~/.config/systemd/user`, `launchctl` or `systemctl`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, EventEmitter, Hsla, ScrollHandle, SharedString, Window, div, px,
};
use tempest_control::schedule::{
    AddScheduleParams, EditScheduleParams, NoopNotifier, ScheduleEnv, ScheduleSummary, TargetSpec,
    add_schedule, edit_schedule, list_schedules, remove_schedule, schedule_history,
    set_schedule_enabled,
};
use tempest_core::agents::PermissionMode;
use tempest_core::config::Paths;
use tempest_core::hosts;
use tempest_core::schedule::{
    NoopScheduler, RunOutcome, RunRecord, RunTrigger, Schedule, ScheduleCadence, ScheduleTarget,
    ScheduledAgent, SchedulerBackend, default_scheduler, hc_session_override_from_env,
    parse_calendar_interval, parse_hhmm, weekday_short,
};
use tempest_core::worktree::{SourceRepo, Worktree};

use tempest_ui::theme;

pub enum ScheduledWorkEvent {
    /// Run a schedule immediately (handled off-thread by `AppView`).
    RunNow(String),
    /// Jump to an agent tab (or its worktree if the tab is gone).
    OpenAgent {
        agent_id: String,
        worktree_path: Option<String>,
    },
    /// Jump to a worktree.
    OpenWorktree(String),
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetMode {
    ExistingWorktree,
    NewWorktree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CadenceKind {
    Hourly,
    Daily,
    Weekdays,
    Weekly,
    Custom,
}

struct ScheduleEditor {
    /// `None` for creating a new schedule, `Some(id)` for editing an existing one.
    editing_id: Option<String>,
    /// Original persisted schedule captured when the editor opened so Save sends
    /// a field-level diff and never overwrites concurrent CLI changes (such as
    /// pausing or downgrading permissions).
    baseline: Option<Schedule>,
    name: Entity<InputState>,
    repo_path: String,
    target_mode: TargetMode,
    worktree_path: String,
    worktree_pattern: Entity<InputState>,
    base_branch: Entity<InputState>,
    agent: ScheduledAgent,
    model: Entity<InputState>,
    effort: Entity<InputState>,
    permission_mode: PermissionMode,
    cadence_kind: CadenceKind,
    minute_input: Entity<InputState>,
    time_input: Entity<InputState>,
    weekday: u8,
    custom_input: Entity<InputState>,
    prompt: Entity<TextareaState>,
    enabled: bool,
    form_error: Option<String>,
}

pub struct ScheduledWorkView {
    paths: Paths,
    backend: Arc<dyn SchedulerBackend>,
    /// Explicit CLI binary override for non-live tests (`None` in live mode so
    /// `resolve_tempest_binary` validates the sibling/PATH CLI channel).
    tempest_binary_override: Option<PathBuf>,
    hc_session_override: Option<String>,
    repos: Vec<SourceRepo>,
    worktrees: HashMap<String, Vec<Worktree>>,
    schedules: Vec<ScheduleSummary>,
    history: Vec<RunRecord>,
    selected_schedule_id: Option<String>,
    confirm_delete_id: Option<String>,
    editor: Option<ScheduleEditor>,
    busy: bool,
    refresh_gen: u64,
    status_message: Option<String>,
    error: Option<String>,
    schedules_scroll: ScrollHandle,
    history_scroll: ScrollHandle,
    editor_scroll: ScrollHandle,
}

impl EventEmitter<ScheduledWorkEvent> for ScheduledWorkView {}

fn scheduler_for(live: bool) -> Arc<dyn SchedulerBackend> {
    if live { Arc::from(default_scheduler()) } else { Arc::new(NoopScheduler::default()) }
}

fn load_snapshot(
    paths: Paths,
    backend: Arc<dyn SchedulerBackend>,
    tempest_binary_override: Option<PathBuf>,
    hc_session_override: Option<String>,
) -> Result<(Vec<ScheduleSummary>, Vec<RunRecord>), String> {
    let notifier = NoopNotifier;
    let env = ScheduleEnv {
        paths: &paths,
        backend: backend.as_ref(),
        tempest_binary: tempest_binary_override.as_deref(),
        hc_session_override: hc_session_override.as_deref(),
        connect_session: None,
        notifier: &notifier,
        on_host: false,
        cwd: "",
    };
    let schedules = list_schedules(&env, None, None).map_err(|e| e.message)?;
    let history = schedule_history(&env, None, Some(100)).map_err(|e| e.message)?;
    Ok((schedules, history))
}

fn target_matches_baseline(baseline: &ScheduleTarget, target: &TargetSpec) -> bool {
    match (baseline, target) {
        (
            ScheduleTarget::ExistingWorktree { worktree_path },
            TargetSpec::ExistingWorktree { worktree },
        ) => worktree.as_deref().unwrap_or("") == worktree_path,
        (
            ScheduleTarget::NewWorktree { name_pattern: a, base_branch: ab },
            TargetSpec::NewWorktree { name_pattern: b, base_branch: bb },
        ) => a == b && ab == bb,
        _ => false,
    }
}

impl ScheduledWorkView {
    pub fn new(
        paths: Paths,
        live: bool,
        repos: &[SourceRepo],
        worktrees: &HashMap<String, Vec<Worktree>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let tempest_binary_override = (!live).then(|| PathBuf::from("/usr/local/bin/tempest"));
        Self::with_scheduler(
            paths,
            scheduler_for(live),
            tempest_binary_override,
            hc_session_override_from_env(),
            repos,
            worktrees,
            cx,
        )
    }

    pub fn with_scheduler(
        paths: Paths,
        backend: Arc<dyn SchedulerBackend>,
        tempest_binary_override: Option<PathBuf>,
        hc_session_override: Option<String>,
        repos: &[SourceRepo],
        worktrees: &HashMap<String, Vec<Worktree>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            paths,
            backend,
            tempest_binary_override,
            hc_session_override,
            repos: local_repos(repos),
            worktrees: worktrees.clone(),
            schedules: Vec::new(),
            history: Vec::new(),
            selected_schedule_id: None,
            confirm_delete_id: None,
            editor: None,
            busy: false,
            refresh_gen: 0,
            status_message: None,
            error: None,
            schedules_scroll: ScrollHandle::new(),
            history_scroll: ScrollHandle::new(),
            editor_scroll: ScrollHandle::new(),
        };
        view.refresh(cx);
        view
    }

    /// Keep local repositories and worktrees current as `AppView` updates.
    pub fn set_repos(
        &mut self,
        repos: &[SourceRepo],
        worktrees: &HashMap<String, Vec<Worktree>>,
        cx: &mut Context<Self>,
    ) {
        let local = local_repos(repos);
        let unchanged = self.repos.len() == local.len()
            && self.repos.iter().zip(&local).all(|(a, b)| a.id == b.id && a.path == b.path)
            && self.worktrees.len() == worktrees.len()
            && self.worktrees.iter().all(|(k, v)| {
                worktrees.get(k).is_some_and(|other| {
                    other.len() == v.len()
                        && other.iter().zip(v).all(|(a, b)| a.id == b.id && a.path == b.path)
                })
            });
        if unchanged {
            return;
        }
        self.repos = local;
        self.worktrees = worktrees.clone();
        cx.notify();
    }

    pub fn set_run_feedback(
        &mut self,
        message: Option<String>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        self.status_message = message;
        self.error = error;
        self.refresh(cx);
    }

    /// Reload schedules and run history off the main thread. Overlapping
    /// refreshes carry a monotonic generation so stale completions are ignored.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        let generation = self.refresh_gen;
        let paths = self.paths.clone();
        let backend = Arc::clone(&self.backend);
        let tempest_bin = self.tempest_binary_override.clone();
        let hc_override = self.hc_session_override.clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { load_snapshot(paths, backend, tempest_bin, hc_override) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.apply_refresh_result(generation, loaded, cx);
            });
        })
        .detach();
    }

    fn apply_refresh_result(
        &mut self,
        generation: u64,
        loaded: Result<(Vec<ScheduleSummary>, Vec<RunRecord>), String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.refresh_gen {
            return;
        }
        match loaded {
            Ok((schedules, history)) => {
                self.schedules = schedules;
                self.history = history;
                if let Some(selected) = &self.selected_schedule_id
                    && !self.schedules.iter().any(|s| &s.schedule.id == selected)
                {
                    self.selected_schedule_id = None;
                }
            }
            Err(err) => {
                self.error = Some(err);
            }
        }
        cx.notify();
    }

    pub fn open_new_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let default_repo = self.repos.first().map(|r| r.path.clone()).unwrap_or_default();
        let default_wt =
            self.first_worktree_for(&default_repo).unwrap_or_else(|| default_repo.clone());
        self.confirm_delete_id = None;
        self.error = None;
        self.editor = Some(ScheduleEditor {
            editing_id: None,
            baseline: None,
            name: cx
                .new(|cx| InputState::new(window, cx).placeholder("e.g. Morning Dependency Audit")),
            repo_path: default_repo,
            target_mode: TargetMode::ExistingWorktree,
            worktree_path: default_wt,
            worktree_pattern: cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value("scheduled-{name}-{date}")
                    .placeholder("e.g. nightly-{date}")
            }),
            base_branch: cx.new(|cx| {
                InputState::new(window, cx).placeholder("Optional base branch (e.g. main)")
            }),
            agent: ScheduledAgent::Claude,
            model: cx.new(|cx| InputState::new(window, cx).placeholder("Default model")),
            effort: cx.new(|cx| InputState::new(window, cx).placeholder("e.g. low, medium, high")),
            permission_mode: PermissionMode::Default,
            cadence_kind: CadenceKind::Weekdays,
            minute_input: cx.new(|cx| InputState::new(window, cx).default_value("0")),
            time_input: cx.new(|cx| InputState::new(window, cx).default_value("09:00")),
            weekday: 1,
            custom_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value("weekday=mon,hour=9,minute=0")
                    .placeholder("month=1,day=15,hour=9,minute=0; weekday=fri,hour=17,minute=0")
            }),
            prompt: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Instructions the agent runs on each scheduled turn…")
            }),
            enabled: true,
            form_error: None,
        });
        cx.notify();
    }

    pub fn open_edit_editor(
        &mut self,
        schedule: &Schedule,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (target_mode, worktree_path, pattern_val, branch_val) = match &schedule.target {
            ScheduleTarget::ExistingWorktree { worktree_path } => (
                TargetMode::ExistingWorktree,
                worktree_path.clone(),
                "scheduled-{name}-{date}".to_owned(),
                String::new(),
            ),
            ScheduleTarget::NewWorktree { name_pattern, base_branch } => (
                TargetMode::NewWorktree,
                self.first_worktree_for(&schedule.repo_path)
                    .unwrap_or_else(|| schedule.repo_path.clone()),
                name_pattern.clone(),
                base_branch.clone().unwrap_or_default(),
            ),
        };
        let (cadence_kind, minute_val, time_val, weekday, custom_val) = match &schedule.cadence {
            ScheduleCadence::Hourly { minute } => (
                CadenceKind::Hourly,
                minute.to_string(),
                "09:00".to_owned(),
                1,
                "weekday=mon,hour=9,minute=0".to_owned(),
            ),
            ScheduleCadence::Daily { hour, minute } => (
                CadenceKind::Daily,
                "0".to_owned(),
                format!("{hour:02}:{minute:02}"),
                1,
                "weekday=mon,hour=9,minute=0".to_owned(),
            ),
            ScheduleCadence::Weekdays { hour, minute } => (
                CadenceKind::Weekdays,
                "0".to_owned(),
                format!("{hour:02}:{minute:02}"),
                1,
                "weekday=mon,hour=9,minute=0".to_owned(),
            ),
            ScheduleCadence::Weekly { weekday, hour, minute } => (
                CadenceKind::Weekly,
                "0".to_owned(),
                format!("{hour:02}:{minute:02}"),
                *weekday,
                "weekday=mon,hour=9,minute=0".to_owned(),
            ),
            ScheduleCadence::Custom { intervals } => (
                CadenceKind::Custom,
                "0".to_owned(),
                "09:00".to_owned(),
                1,
                intervals.iter().map(|i| i.format_spec()).collect::<Vec<_>>().join("; "),
            ),
        };

        let name_val = schedule.name.clone();
        let model_val = schedule.model.clone().unwrap_or_default();
        let effort_val = schedule.effort.clone().unwrap_or_default();
        let prompt_val = schedule.prompt.clone();

        self.confirm_delete_id = None;
        self.error = None;
        self.editor = Some(ScheduleEditor {
            editing_id: Some(schedule.id.clone()),
            baseline: Some(schedule.clone()),
            name: cx.new(|cx| InputState::new(window, cx).default_value(name_val)),
            repo_path: schedule.repo_path.clone(),
            target_mode,
            worktree_path,
            worktree_pattern: cx.new(|cx| InputState::new(window, cx).default_value(pattern_val)),
            base_branch: cx.new(|cx| InputState::new(window, cx).default_value(branch_val)),
            agent: schedule.agent,
            model: cx.new(|cx| InputState::new(window, cx).default_value(model_val)),
            effort: cx.new(|cx| InputState::new(window, cx).default_value(effort_val)),
            permission_mode: schedule.permission_mode,
            cadence_kind,
            minute_input: cx.new(|cx| InputState::new(window, cx).default_value(minute_val)),
            time_input: cx.new(|cx| InputState::new(window, cx).default_value(time_val)),
            weekday,
            custom_input: cx.new(|cx| InputState::new(window, cx).default_value(custom_val)),
            prompt: cx.new(|cx| TextareaState::new(window, cx).default_value(prompt_val)),
            enabled: schedule.enabled,
            form_error: None,
        });
        cx.notify();
    }

    pub fn save_editor(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(editor) = &self.editor else {
            return;
        };
        let name = editor.name.read(cx).value().trim().to_owned();
        let prompt = editor.prompt.read(cx).value().trim().to_owned();
        let repo_path = editor.repo_path.clone();
        if repo_path.is_empty() {
            if let Some(ed) = &mut self.editor {
                ed.form_error =
                    Some("Add a local repository first before creating a schedule.".into());
            }
            cx.notify();
            return;
        }
        let cadence = match editor.cadence_kind {
            CadenceKind::Hourly => {
                let raw = editor.minute_input.read(cx).value().trim().to_owned();
                match raw.parse::<u8>() {
                    Ok(min) if min <= 59 => ScheduleCadence::Hourly { minute: min },
                    _ => {
                        if let Some(ed) = &mut self.editor {
                            ed.form_error = Some("Hourly minute must be 0..=59.".into());
                        }
                        cx.notify();
                        return;
                    }
                }
            }
            CadenceKind::Daily => match parse_hhmm(&editor.time_input.read(cx).value()) {
                Ok((hour, minute)) => ScheduleCadence::Daily { hour, minute },
                Err(err) => {
                    if let Some(ed) = &mut self.editor {
                        ed.form_error = Some(err);
                    }
                    cx.notify();
                    return;
                }
            },
            CadenceKind::Weekdays => match parse_hhmm(&editor.time_input.read(cx).value()) {
                Ok((hour, minute)) => ScheduleCadence::Weekdays { hour, minute },
                Err(err) => {
                    if let Some(ed) = &mut self.editor {
                        ed.form_error = Some(err);
                    }
                    cx.notify();
                    return;
                }
            },
            CadenceKind::Weekly => match parse_hhmm(&editor.time_input.read(cx).value()) {
                Ok((hour, minute)) => {
                    ScheduleCadence::Weekly { weekday: editor.weekday, hour, minute }
                }
                Err(err) => {
                    if let Some(ed) = &mut self.editor {
                        ed.form_error = Some(err);
                    }
                    cx.notify();
                    return;
                }
            },
            CadenceKind::Custom => {
                let raw = editor.custom_input.read(cx).value().to_string();
                let mut intervals = Vec::new();
                for piece in raw.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                    match parse_calendar_interval(piece) {
                        Ok(interval) => intervals.push(interval),
                        Err(err) => {
                            if let Some(ed) = &mut self.editor {
                                ed.form_error = Some(err);
                            }
                            cx.notify();
                            return;
                        }
                    }
                }
                if intervals.is_empty() {
                    if let Some(ed) = &mut self.editor {
                        ed.form_error = Some(
                            "Enter at least one calendar rule (e.g. day=1,hour=9,minute=0).".into(),
                        );
                    }
                    cx.notify();
                    return;
                }
                ScheduleCadence::Custom { intervals }
            }
        };

        let target = match editor.target_mode {
            TargetMode::ExistingWorktree => TargetSpec::ExistingWorktree {
                worktree: (!editor.worktree_path.is_empty()).then(|| editor.worktree_path.clone()),
            },
            TargetMode::NewWorktree => {
                let pattern = editor.worktree_pattern.read(cx).value().trim().to_owned();
                let branch = editor.base_branch.read(cx).value().trim().to_owned();
                TargetSpec::NewWorktree {
                    name_pattern: pattern,
                    base_branch: (!branch.is_empty()).then_some(branch),
                }
            }
        };
        let model = {
            let v = editor.model.read(cx).value().trim().to_owned();
            (!v.is_empty()).then_some(v)
        };
        let effort = {
            let v = editor.effort.read(cx).value().trim().to_owned();
            (!v.is_empty()).then_some(v)
        };
        let editing_id = editor.editing_id.clone();
        let baseline = editor.baseline.clone();
        let agent = editor.agent;
        let permission_mode = editor.permission_mode;
        let enabled = editor.enabled;
        let paths = self.paths.clone();
        let backend = Arc::clone(&self.backend);
        let tempest_bin = self.tempest_binary_override.clone();
        let hc_override = self.hc_session_override.clone();

        self.busy = true;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let notifier = NoopNotifier;
                    let env = ScheduleEnv {
                        paths: &paths,
                        backend: backend.as_ref(),
                        tempest_binary: tempest_bin.as_deref(),
                        hc_session_override: hc_override.as_deref(),
                        connect_session: None,
                        notifier: &notifier,
                        on_host: false,
                        cwd: &repo_path,
                    };
                    match editing_id {
                        None => add_schedule(
                            &env,
                            AddScheduleParams {
                                name,
                                repo: Some(repo_path.clone()),
                                target,
                                agent,
                                model,
                                effort,
                                permission_mode,
                                prompt,
                                cadence,
                                enabled,
                            },
                        )
                        .map(|r| format!("Saved schedule '{}'", r.schedule.name))
                        .map_err(|e| e.message),
                        Some(id) => {
                            // Diff against the editor's baseline snapshot so unchanged
                            // fields (such as enabled or permission_mode) never clobber
                            // concurrent CLI pauses or permission downgrades.
                            let patch = match baseline.as_ref() {
                                Some(base) => EditScheduleParams {
                                    name: (name != base.name).then_some(name),
                                    repo: (repo_path != base.repo_path)
                                        .then_some(repo_path.clone()),
                                    target: (!target_matches_baseline(&base.target, &target))
                                        .then_some(target),
                                    base_branch: None,
                                    agent: (agent != base.agent).then_some(agent),
                                    model: (model != base.model).then_some(model),
                                    effort: (effort != base.effort).then_some(effort),
                                    permission_mode: (permission_mode != base.permission_mode)
                                        .then_some(permission_mode),
                                    prompt: (prompt != base.prompt).then_some(prompt),
                                    cadence: (cadence.normalized() != base.cadence.normalized())
                                        .then_some(cadence),
                                    enabled: (enabled != base.enabled).then_some(enabled),
                                },
                                None => EditScheduleParams {
                                    name: Some(name),
                                    repo: Some(repo_path.clone()),
                                    target: Some(target),
                                    base_branch: None,
                                    agent: Some(agent),
                                    model: Some(model),
                                    effort: Some(effort),
                                    permission_mode: Some(permission_mode),
                                    prompt: Some(prompt),
                                    cadence: Some(cadence),
                                    enabled: Some(enabled),
                                },
                            };
                            edit_schedule(&env, &id, patch)
                                .map(|r| format!("Updated schedule '{}'", r.schedule.name))
                                .map_err(|e| e.message)
                        }
                    }
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(msg) => {
                        this.editor = None;
                        this.error = None;
                        this.status_message = Some(msg);
                        this.refresh(cx);
                    }
                    Err(err) => {
                        if let Some(ed) = &mut this.editor {
                            ed.form_error = Some(err);
                        } else {
                            this.error = Some(err);
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn toggle_enabled(&mut self, id: String, enabled: bool, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let paths = self.paths.clone();
        let backend = Arc::clone(&self.backend);
        let tempest_bin = self.tempest_binary_override.clone();
        let hc_override = self.hc_session_override.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let notifier = NoopNotifier;
                    let env = ScheduleEnv {
                        paths: &paths,
                        backend: backend.as_ref(),
                        tempest_binary: tempest_bin.as_deref(),
                        hc_session_override: hc_override.as_deref(),
                        connect_session: None,
                        notifier: &notifier,
                        on_host: false,
                        cwd: "",
                    };
                    set_schedule_enabled(&env, &id, enabled)
                        .map(|r| {
                            if enabled {
                                format!("Enabled '{}'", r.schedule.name)
                            } else {
                                format!("Paused '{}'", r.schedule.name)
                            }
                        })
                        .map_err(|e| e.message)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(msg) => {
                        this.status_message = Some(msg);
                        this.refresh(cx);
                    }
                    Err(err) => {
                        this.error = Some(err);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn delete_schedule(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.confirm_delete_id = None;
        self.error = None;
        cx.notify();
        let paths = self.paths.clone();
        let backend = Arc::clone(&self.backend);
        let hc_override = self.hc_session_override.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let notifier = NoopNotifier;
                    let env = ScheduleEnv {
                        paths: &paths,
                        backend: backend.as_ref(),
                        tempest_binary: None,
                        hc_session_override: hc_override.as_deref(),
                        connect_session: None,
                        notifier: &notifier,
                        on_host: false,
                        cwd: "",
                    };
                    remove_schedule(&env, &id)
                        .map(|r| format!("Deleted '{}'", r.name))
                        .map_err(|e| e.message)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(msg) => {
                        this.status_message = Some(msg);
                        this.refresh(cx);
                    }
                    Err(err) => {
                        this.error = Some(err);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn first_worktree_for(&self, repo_path: &str) -> Option<String> {
        let repo = self.repos.iter().find(|r| r.path == repo_path)?;
        self.worktrees.get(&repo.id).and_then(|list| list.first()).map(|w| w.path.clone())
    }

    fn worktrees_for_repo(&self, repo_path: &str) -> Vec<Worktree> {
        let Some(repo) = self.repos.iter().find(|r| r.path == repo_path) else {
            return Vec::new();
        };
        self.worktrees.get(&repo.id).cloned().unwrap_or_default()
    }

    fn repo_name_for(&self, repo_path: &str) -> String {
        self.repos.iter().find(|r| r.path == repo_path).map(|r| r.name.clone()).unwrap_or_else(
            || repo_path.rsplit('/').find(|p| !p.is_empty()).unwrap_or(repo_path).to_owned(),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_scheduler(
        &mut self,
        backend: Arc<dyn SchedulerBackend>,
        hc_session_override: Option<String>,
    ) {
        self.backend = backend;
        self.hc_session_override = hc_session_override;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn current_refresh_gen(&self) -> u64 {
        self.refresh_gen
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn inject_refresh_completion(
        &mut self,
        generation: u64,
        schedules: Vec<ScheduleSummary>,
        history: Vec<RunRecord>,
        cx: &mut Context<Self>,
    ) {
        self.apply_refresh_result(generation, Ok((schedules, history)), cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_busy(&self) -> bool {
        self.busy
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_busy_for_test(&mut self, busy: bool) {
        self.busy = busy;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn schedule_count(&self) -> usize {
        self.schedules.len()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn history_count(&self) -> usize {
        self.history.len()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn has_editor(&self) -> bool {
        self.editor.is_some()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn editor_permission_warning(&self) -> Option<&'static str> {
        self.editor.as_ref().and_then(|e| e.permission_mode.warning())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_editor_test_fields(
        &mut self,
        name: &str,
        prompt: &str,
        permission_mode: PermissionMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = &mut self.editor {
            editor.name.update(cx, |s, cx| s.set_value(name.to_owned(), window, cx));
            editor.prompt.update(cx, |s, cx| s.set_value(prompt.to_owned(), window, cx));
            editor.permission_mode = permission_mode;
            cx.notify();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_editor_name_for_test(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = &mut self.editor {
            editor.name.update(cx, |s, cx| s.set_value(name.to_owned(), window, cx));
            cx.notify();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn feedback_state(&self) -> (Option<&str>, Option<&str>) {
        (self.status_message.as_deref(), self.error.as_deref())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn schedule_ids(&self) -> Vec<String> {
        self.schedules.iter().map(|s| s.schedule.id.clone()).collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn schedule_enabled(&self, id: &str) -> Option<bool> {
        self.schedules.iter().find(|s| s.schedule.id == id).map(|s| s.schedule.enabled)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn trigger_open_run(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(run) = self.history.get(index) {
            if let Some(agent_id) = &run.agent_id {
                cx.emit(ScheduledWorkEvent::OpenAgent {
                    agent_id: agent_id.clone(),
                    worktree_path: run.worktree_path.clone(),
                });
            } else if let Some(path) = &run.worktree_path {
                cx.emit(ScheduledWorkEvent::OpenWorktree(path.clone()));
            }
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let how = if cfg!(target_os = "linux") {
            "Runs from systemd user timers"
        } else {
            "Runs via macOS launchd"
        };
        let subtitle =
            format!("{how} with Tempest closed ({} channel).", tempest_core::config::CHANNEL);
        div()
            .flex_none()
            .px_5()
            .py_3()
            .flex()
            .items_center()
            .gap_3()
            .bg(theme::mantle())
            .border_b_1()
            .border_color(theme::surface0())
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
                            .gap_2()
                            .child(
                                Icon::new(IconName::Clock)
                                    .with_size(px(16.))
                                    .text_color(theme::blue()),
                            )
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Scheduled Work"),
                            ),
                    )
                    .child(div().text_size(px(11.)).text_color(theme::overlay()).child(subtitle)),
            )
            .child(
                Button::new("scheduled-new")
                    .primary()
                    .xsmall()
                    .icon(IconName::Plus)
                    .label("New Schedule")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| this.open_new_editor(window, cx))),
            )
            .child(
                Button::new("scheduled-refresh")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RefreshCw)
                    .tooltip("Refresh")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                Button::new("scheduled-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::X)
                    .tooltip("Close")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ScheduledWorkEvent::Close))),
            )
            .into_any_element()
    }

    fn render_banner(&self) -> Option<AnyElement> {
        if let Some(error) = &self.error {
            return Some(
                div()
                    .flex_none()
                    .px_5()
                    .py_2()
                    .bg(theme::red().opacity(0.12))
                    .border_b_1()
                    .border_color(theme::red().opacity(0.35))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .child(Icon::new(IconName::CircleAlert).with_size(px(14.)))
                    .child(error.clone())
                    .into_any_element(),
            );
        }
        if let Some(msg) = &self.status_message {
            return Some(
                div()
                    .flex_none()
                    .px_5()
                    .py_1p5()
                    .bg(theme::surface0())
                    .border_b_1()
                    .border_color(theme::surface1())
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(msg.clone())
                    .into_any_element(),
            );
        }
        None
    }

    fn render_schedule_row(&self, item: &ScheduleSummary, cx: &mut Context<Self>) -> AnyElement {
        let s = &item.schedule;
        let id = s.id.clone();
        let selected = self.selected_schedule_id.as_deref() == Some(id.as_str());
        let confirming = self.confirm_delete_id.as_deref() == Some(id.as_str());
        let target_label = match &s.target {
            ScheduleTarget::ExistingWorktree { worktree_path } => {
                let wt = worktree_path.rsplit('/').find(|p| !p.is_empty()).unwrap_or(worktree_path);
                format!("{} / {wt}", self.repo_name_for(&s.repo_path))
            }
            ScheduleTarget::NewWorktree { name_pattern, base_branch } => {
                let branch =
                    base_branch.as_deref().map(|b| format!(" from {b}")).unwrap_or_default();
                format!("{} / new:{name_pattern}{branch}", self.repo_name_for(&s.repo_path))
            }
        };

        let next_label = match &item.next_run_at {
            Some(iso) => format!("Next: {}", short_local_time(iso)),
            None => "Paused".into(),
        };

        let last_pill = item.last_run.as_ref().map(|run| {
            let (color, text) = outcome_badge(run.outcome, run.trigger);
            pill(color, text)
        });

        let perm_pill = s.permission_mode.is_permissive().then(|| {
            pill(
                if s.permission_mode == PermissionMode::Bypass {
                    theme::red()
                } else {
                    theme::yellow()
                },
                s.permission_mode.as_str(),
            )
        });

        let id_select = id.clone();
        let id_toggle = id.clone();
        let enabled_now = s.enabled;
        let id_run = id.clone();
        let schedule_for_edit = s.clone();
        let id_ask_del = id.clone();
        let id_do_del = id.clone();

        let mut card = div()
            .id(SharedString::from(format!("schedule-row-{id}")))
            .w_full()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(if selected { theme::blue() } else { theme::surface0() })
            .bg(if selected { theme::surface0().opacity(0.65) } else { theme::mantle() })
            .flex()
            .flex_col()
            .gap_2()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.selected_schedule_id.as_deref() == Some(id_select.as_str()) {
                    this.selected_schedule_id = None;
                } else {
                    this.selected_schedule_id = Some(id_select.clone());
                }
                cx.notify();
            }))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Checkbox::new(SharedString::from(format!("schedule-enable-{id}")))
                            .checked(enabled_now)
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                cx.stop_propagation();
                                this.toggle_enabled(id_toggle.clone(), *checked, cx);
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if enabled_now {
                                        theme::text()
                                    } else {
                                        theme::overlay()
                                    })
                                    .truncate()
                                    .child(s.name.clone()),
                            )
                            .child(pill(theme::blue(), s.agent.label()))
                            .children(perm_pill)
                            .children(last_pill),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!("schedule-run-{id}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(IconName::Play).text_color(theme::green()))
                                    .tooltip("Run Now")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.busy = true;
                                        this.error = None;
                                        this.status_message =
                                            Some("Starting scheduled run…".into());
                                        cx.notify();
                                        cx.emit(ScheduledWorkEvent::RunNow(id_run.clone()));
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("schedule-edit-{id}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Pencil)
                                    .tooltip("Edit")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.open_edit_editor(&schedule_for_edit, window, cx);
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("schedule-del-{id}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Trash)
                                    .tooltip("Delete")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.confirm_delete_id = Some(id_ask_del.clone());
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_3()
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(item.cadence_label.clone())
                    .child(div().text_color(theme::overlay()).child("•"))
                    .child(next_label)
                    .child(div().text_color(theme::overlay()).child("•"))
                    .child(div().truncate().child(target_label)),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .truncate()
                    .child(s.prompt.clone()),
            );

        if confirming {
            card = card.child(
                div()
                    .w_full()
                    .mt_1()
                    .p_2()
                    .rounded_sm()
                    .bg(theme::red().opacity(0.1))
                    .border_1()
                    .border_color(theme::red().opacity(0.35))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().text_size(px(11.)).text_color(theme::red()).child(
                        if cfg!(target_os = "linux") {
                            "Delete this schedule and remove its user timer?"
                        } else {
                            "Delete this schedule and unload its LaunchAgent?"
                        },
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!(
                                    "schedule-cancel-del-{id}"
                                )))
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.confirm_delete_id = None;
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "schedule-confirm-del-{id}"
                                )))
                                .danger()
                                .xsmall()
                                .label("Delete")
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.delete_schedule(id_do_del.clone(), cx);
                                    },
                                )),
                            ),
                    ),
            );
        }

        card.into_any_element()
    }

    fn render_history_row(&self, run: &RunRecord, cx: &mut Context<Self>) -> AnyElement {
        let (color, badge_text) = outcome_badge(run.outcome, run.trigger);
        let time_label = short_local_time(&run.started_at);
        let agent_id = run.agent_id.clone();
        let wt_path = run.worktree_path.clone();
        let row_id = run.id.clone();

        let mut actions = div().flex().items_center().gap_1();
        if let Some(aid) = agent_id {
            let wt = wt_path.clone();
            actions = actions.child(
                Button::new(SharedString::from(format!("history-agent-{row_id}")))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Bot)
                    .label("Agent Tab")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ScheduledWorkEvent::OpenAgent {
                            agent_id: aid.clone(),
                            worktree_path: wt.clone(),
                        });
                    })),
            );
        }
        if let Some(path) = wt_path {
            let wt_name = path.rsplit('/').find(|p| !p.is_empty()).unwrap_or(&path).to_owned();
            actions = actions.child(
                Button::new(SharedString::from(format!("history-wt-{row_id}")))
                    .ghost()
                    .xsmall()
                    .icon(IconName::FolderOpen)
                    .label(wt_name)
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(ScheduledWorkEvent::OpenWorktree(path.clone()));
                    })),
            );
        }

        let detail = run.error.as_ref().or(run.warning.as_ref());

        div()
            .w_full()
            .p_2p5()
            .rounded_md()
            .border_1()
            .border_color(theme::surface0())
            .bg(theme::mantle())
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(pill(color, badge_text))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .truncate()
                            .child(run.schedule_name.clone()),
                    )
                    .child(div().text_size(px(11.)).text_color(theme::overlay()).child(time_label)),
            )
            .when_some(detail, |el, text| {
                el.child(
                    div()
                        .text_size(px(11.))
                        .text_color(if run.outcome == RunOutcome::Failed {
                            theme::red()
                        } else {
                            theme::subtext()
                        })
                        .child(text.clone()),
                )
            })
            .child(actions)
            .into_any_element()
    }

    fn render_editor(&self, editor: &ScheduleEditor, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let repos = self.repos.clone();
        let current_repo_name = if editor.repo_path.is_empty() {
            "Choose repository…".to_owned()
        } else {
            self.repo_name_for(&editor.repo_path)
        };
        let repo_worktrees = self.worktrees_for_repo(&editor.repo_path);
        let current_wt_name = repo_worktrees
            .iter()
            .find(|w| w.path == editor.worktree_path)
            .map(|w| w.name.clone())
            .unwrap_or_else(|| {
                editor
                    .worktree_path
                    .rsplit('/')
                    .find(|p| !p.is_empty())
                    .unwrap_or("Choose worktree…")
                    .to_owned()
            });

        let title = if editor.editing_id.is_some() { "Edit Schedule" } else { "New Schedule" };

        let repo_view = view.clone();
        let wt_view = view.clone();

        let mut form = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(
                        Button::new("editor-cancel-top")
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.editor = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(field_row("Name", Input::new(&editor.name).small().into_any_element()))
            .child(field_row(
                "Repository (local only)",
                Button::new("editor-repo-picker")
                    .outline()
                    .xsmall()
                    .label(current_repo_name)
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu: PopupMenu, _, _| {
                        for repo in &repos {
                            let (view, path) = (repo_view.clone(), repo.path.clone());
                            menu = menu.item(PopupMenuItem::new(repo.name.clone()).on_click(
                                move |_, _, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        let first_wt = this
                                            .first_worktree_for(&path)
                                            .unwrap_or_else(|| path.clone());
                                        if let Some(ed) = &mut this.editor {
                                            ed.repo_path = path.clone();
                                            ed.worktree_path = first_wt;
                                        }
                                        cx.notify();
                                    });
                                },
                            ));
                        }
                        menu
                    })
                    .into_any_element(),
            ))
            .child(field_row(
                "Where to run",
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(choice_button(
                        "target-existing",
                        "Existing Worktree",
                        editor.target_mode == TargetMode::ExistingWorktree,
                        cx.listener(|this, _, _, cx| {
                            if let Some(ed) = &mut this.editor {
                                ed.target_mode = TargetMode::ExistingWorktree;
                                cx.notify();
                            }
                        }),
                    ))
                    .child(choice_button(
                        "target-new",
                        "New Worktree per Run",
                        editor.target_mode == TargetMode::NewWorktree,
                        cx.listener(|this, _, _, cx| {
                            if let Some(ed) = &mut this.editor {
                                ed.target_mode = TargetMode::NewWorktree;
                                cx.notify();
                            }
                        }),
                    ))
                    .into_any_element(),
            ));

        form = match editor.target_mode {
            TargetMode::ExistingWorktree => form.child(field_row(
                "Worktree",
                Button::new("editor-wt-picker")
                    .outline()
                    .xsmall()
                    .label(current_wt_name)
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu: PopupMenu, _, _| {
                        for wt in &repo_worktrees {
                            let (view, path) = (wt_view.clone(), wt.path.clone());
                            menu = menu.item(PopupMenuItem::new(wt.name.clone()).on_click(
                                move |_, _, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        if let Some(ed) = &mut this.editor {
                                            ed.worktree_path = path.clone();
                                        }
                                        cx.notify();
                                    });
                                },
                            ));
                        }
                        menu
                    })
                    .into_any_element(),
            )),
            TargetMode::NewWorktree => form
                .child(field_row(
                    "Worktree name pattern ({date}, {time}, {datetime}, {name})",
                    Input::new(&editor.worktree_pattern).small().into_any_element(),
                ))
                .child(field_row(
                    "Base branch (optional)",
                    Input::new(&editor.base_branch).small().into_any_element(),
                )),
        };

        // Agent selector.
        let mut agent_row = div().flex().items_center().gap_2();
        for kind in ScheduledAgent::ALL {
            agent_row = agent_row.child(choice_button(
                SharedString::from(format!("agent-{}", kind.as_str())),
                kind.label(),
                editor.agent == kind,
                cx.listener(move |this, _, _, cx| {
                    if let Some(ed) = &mut this.editor {
                        ed.agent = kind;
                        if !kind.supports_permission_mode(ed.permission_mode) {
                            ed.permission_mode = PermissionMode::Default;
                        }
                        cx.notify();
                    }
                }),
            ));
        }
        form = form.child(field_row("Agent", agent_row.into_any_element())).child(
            div()
                .w_full()
                .flex()
                .gap_3()
                .child(div().flex_1().child(field_row(
                    "Model (optional)",
                    Input::new(&editor.model).small().into_any_element(),
                )))
                .child(div().flex_1().child(field_row(
                    "Effort (optional)",
                    Input::new(&editor.effort).small().into_any_element(),
                ))),
        );

        // Permission mode selector + safety warning.
        let mut perm_row = div().flex().items_center().flex_wrap().gap_2();
        for mode in [
            PermissionMode::Default,
            PermissionMode::Plan,
            PermissionMode::AutoEdit,
            PermissionMode::Bypass,
        ] {
            if !editor.agent.supports_permission_mode(mode) {
                continue;
            }
            perm_row = perm_row.child(choice_button(
                SharedString::from(format!("perm-{}", mode.as_str())),
                mode.label(),
                editor.permission_mode == mode,
                cx.listener(move |this, _, _, cx| {
                    if let Some(ed) = &mut this.editor {
                        ed.permission_mode = mode;
                        cx.notify();
                    }
                }),
            ));
        }
        form = form.child(field_row("Permission mode", perm_row.into_any_element()));
        if let Some(warning) = editor.permission_mode.warning() {
            let color = if editor.permission_mode == PermissionMode::Bypass {
                theme::red()
            } else {
                theme::yellow()
            };
            form = form.child(
                div()
                    .w_full()
                    .p_2p5()
                    .rounded_md()
                    .bg(color.opacity(0.12))
                    .border_1()
                    .border_color(color.opacity(0.4))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .text_color(color)
                    .child(Icon::new(IconName::TriangleAlert).with_size(px(14.)))
                    .child(warning),
            );
        }

        // Cadence selector.
        let cadences = [
            (CadenceKind::Hourly, "Hourly"),
            (CadenceKind::Daily, "Daily"),
            (CadenceKind::Weekdays, "Weekdays"),
            (CadenceKind::Weekly, "Weekly"),
            (CadenceKind::Custom, "Custom"),
        ];
        let mut cad_row = div().flex().items_center().gap_2();
        for (kind, label) in cadences {
            cad_row = cad_row.child(choice_button(
                SharedString::from(format!("cadence-{label}")),
                label,
                editor.cadence_kind == kind,
                cx.listener(move |this, _, _, cx| {
                    if let Some(ed) = &mut this.editor {
                        ed.cadence_kind = kind;
                        cx.notify();
                    }
                }),
            ));
        }
        form = form.child(field_row("When", cad_row.into_any_element()));

        form = match editor.cadence_kind {
            CadenceKind::Hourly => form.child(field_row(
                "Minute past the hour (0–59)",
                Input::new(&editor.minute_input).small().into_any_element(),
            )),
            CadenceKind::Daily | CadenceKind::Weekdays => form.child(field_row(
                "Time (24-hour HH:MM, local time)",
                Input::new(&editor.time_input).small().into_any_element(),
            )),
            CadenceKind::Weekly => {
                let mut days = div().flex().items_center().gap_1();
                for wd in 0..7u8 {
                    days = days.child(choice_button(
                        SharedString::from(format!("wd-{wd}")),
                        weekday_short(wd),
                        editor.weekday == wd,
                        cx.listener(move |this, _, _, cx| {
                            if let Some(ed) = &mut this.editor {
                                ed.weekday = wd;
                                cx.notify();
                            }
                        }),
                    ));
                }
                form.child(field_row("Day of week", days.into_any_element())).child(field_row(
                    "Time (24-hour HH:MM, local time)",
                    Input::new(&editor.time_input).small().into_any_element(),
                ))
            }
            CadenceKind::Custom => form.child(field_row(
                "StartCalendarInterval rules (semicolon-separated: month, day, weekday, hour, minute)",
                Input::new(&editor.custom_input).small().into_any_element(),
            )),
        };

        form = form
            .child(field_row(
                "Prompt",
                div()
                    .w_full()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface1())
                    .bg(theme::base())
                    .p_1()
                    .child(Textarea::new(&editor.prompt).appearance(false).h(px(110.)))
                    .into_any_element(),
            ))
            .child(
                div().flex().items_center().gap_2().child(
                    Checkbox::new("editor-enabled")
                        .checked(editor.enabled)
                        .label(if cfg!(target_os = "linux") {
                            "Enabled (starts its user timer immediately)"
                        } else {
                            "Enabled (installs LaunchAgent immediately)"
                        })
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            if let Some(ed) = &mut this.editor {
                                ed.enabled = *checked;
                                cx.notify();
                            }
                        })),
                ),
            )
            .when_some(editor.form_error.as_ref(), |el, err| {
                el.child(div().text_size(px(12.)).text_color(theme::red()).child(err.clone()))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .pt_2()
                    .child(
                        Button::new("editor-cancel").outline().xsmall().label("Cancel").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.editor = None;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        Button::new("editor-save")
                            .primary()
                            .xsmall()
                            .label("Save Schedule")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.save_editor(cx))),
                    ),
            );

        div()
            .id("scheduled-editor-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.editor_scroll)
            .child(div().max_w(px(720.)).child(form))
            .into_any_element()
    }
}

impl Render for ScheduledWorkView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .text_color(theme::text())
            .child(self.render_header(cx));

        if let Some(banner) = self.render_banner() {
            root = root.child(banner);
        }

        if let Some(editor) = &self.editor {
            return root.child(self.render_editor(editor, cx));
        }

        // Two-column layout: Schedules on the left, Run History on the right.
        let schedules_pane = if self.schedules.is_empty() {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .p_6()
                .child(Icon::new(IconName::Clock).with_size(px(28.)).text_color(theme::overlay()))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .child("No scheduled runs yet"),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::overlay())
                        .child(format!(
                            "Create a schedule to run Claude, Codex, Pi or Antigravity via {} even when Tempest is closed.",
                            tempest_core::schedule::SCHEDULER_NAME
                        )),
                )
                .child(
                    Button::new("scheduled-empty-new")
                        .primary()
                        .xsmall()
                        .icon(IconName::Plus)
                        .label("New Schedule")
                        .on_click(cx.listener(|this, _, window, cx| this.open_new_editor(window, cx))),
                )
                .into_any_element()
        } else {
            let rows: Vec<AnyElement> =
                self.schedules.iter().map(|item| self.render_schedule_row(item, cx)).collect();
            div()
                .id("schedules-list-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.schedules_scroll)
                .p_4()
                .flex()
                .flex_col()
                .gap_2()
                .children(rows)
                .into_any_element()
        };

        let filtered_history: Vec<&RunRecord> = self
            .history
            .iter()
            .filter(|run| {
                self.selected_schedule_id.as_deref().is_none_or(|id| run.schedule_id == id)
            })
            .collect();
        let history_heading = match &self.selected_schedule_id {
            Some(id) => self
                .schedules
                .iter()
                .find(|s| &s.schedule.id == id)
                .map(|s| format!("Run History — {}", s.schedule.name))
                .unwrap_or_else(|| "Run History".into()),
            None => "Run History (All)".into(),
        };
        let history_rows: Vec<AnyElement> =
            filtered_history.into_iter().map(|run| self.render_history_row(run, cx)).collect();

        let history_pane = div()
            .w(px(380.))
            .flex_none()
            .h_full()
            .border_l_1()
            .border_color(theme::surface0())
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .py_2p5()
                    .border_b_1()
                    .border_color(theme::surface0())
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(history_heading),
                    )
                    .when(self.selected_schedule_id.is_some(), |el| {
                        el.child(
                            Button::new("history-show-all")
                                .ghost()
                                .xsmall()
                                .label("Show all")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.selected_schedule_id = None;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(if history_rows.is_empty() {
                div()
                    .flex_1()
                    .p_5()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("No runs recorded yet.")
                    .into_any_element()
            } else {
                div()
                    .id("schedules-history-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.history_scroll)
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(history_rows)
                    .into_any_element()
            });

        root.child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .child(div().flex_1().min_w_0().h_full().flex().flex_col().child(schedules_pane))
                .child(history_pane),
        )
    }
}

fn local_repos(repos: &[SourceRepo]) -> Vec<SourceRepo> {
    repos.iter().filter(|r| !hosts::is_host_path(&r.path)).cloned().collect()
}

fn field_row(label: &'static str, control: AnyElement) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_size(px(11.)).text_color(theme::subtext()).child(label))
        .child(control)
        .into_any_element()
}

fn choice_button(
    id: impl Into<gpui_kit::ElementId>,
    label: &'static str,
    selected: bool,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let btn = Button::new(id).xsmall().label(label).on_click(on_click);
    if selected { btn.primary().into_any_element() } else { btn.outline().into_any_element() }
}

fn pill(color: Hsla, text: impl Into<SharedString>) -> AnyElement {
    div()
        .flex_none()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .bg(color.opacity(0.15))
        .text_size(px(10.))
        .text_color(color)
        .child(text.into())
        .into_any_element()
}

fn outcome_badge(outcome: RunOutcome, trigger: RunTrigger) -> (Hsla, String) {
    let suffix = if trigger == RunTrigger::CatchUp { " · catch-up" } else { "" };
    match outcome {
        RunOutcome::Launched => (theme::green(), format!("Launched{suffix}")),
        RunOutcome::Failed => (theme::red(), format!("Failed{suffix}")),
        RunOutcome::SkippedOverlap => (theme::yellow(), "Skipped (overlap)".into()),
        RunOutcome::SkippedConcurrencyCap => (theme::yellow(), "Skipped (limit)".into()),
        RunOutcome::SkippedDuplicate => (theme::overlay(), "Skipped".into()),
    }
}

fn short_local_time(iso: &str) -> String {
    let Some(ms) = tempest_core::time::parse_iso8601(iso).and_then(|v| u64::try_from(v).ok())
    else {
        return iso.to_owned();
    };
    tempest_core::schedule::LocalDateTime::from_epoch_ms(ms)
        .map(|dt| dt.to_string())
        .unwrap_or_else(|| iso.to_owned())
}
