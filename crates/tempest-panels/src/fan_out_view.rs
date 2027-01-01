//! Compare Agent Runs: side-by-side view of multi-agent fan-out runs,
//! covering the window as Worktree Manager and PR Review do.
//!
//! Diff stats, changed file lists, uncommitted-change checks, and optional
//! contestant-vs-contestant file diffs all run off the main thread; this view
//! only paints what came back and emits user actions back to [`AppView`].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Disableable, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, EventEmitter, Hsla, ScrollHandle, SharedString, Window, div, px,
};
use parking_lot::Mutex;
use tempest_core::diff::{CONTEXT, Row, RowKind, side_by_side, unified};
use tempest_core::fan_out::{
    FanOutContestant, FanOutRun, WorktreeIdentity, read_worktree_file_for_diff_verified,
    shared_changed_files,
};
use tempest_core::vcs::DiffStats;
use tempest_core::worktree::WorktreeManager;

use tempest_ui::theme;

/// Live status of one contestant's agent, derived from Tempest's attention state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ContestantStatus {
    NeedsInput,
    Working,
    Done,
    Idle,
    #[default]
    NotRunning,
}

/// Live state pushed from [`AppView`] for one contestant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContestantLive {
    pub status: ContestantStatus,
    /// Cheaply known PR check summary (e.g. `"3/3 checks passed"`), only when
    /// GitHub PR details have already been fetched for this worktree.
    pub checks_summary: Option<String>,
    /// True if the worktree is currently known to exist in Tempest.
    pub worktree_exists: bool,
    /// Whether it is in the sidebar.
    pub listed: bool,
    /// The clone it is of there, for one on a host.
    pub host_repo: Option<String>,
    /// The branch it has there, as last listed.
    pub host_branch: Option<String>,
}

/// Events emitted from [`FanOutView`] back to [`AppView`].
pub enum FanOutViewEvent {
    StartNewRun,
    RefreshRuns,
    SelectedRunChanged,
    GoToAgent {
        worktree_path: String,
        agent_id: Option<String>,
        expected_identity: Option<WorktreeIdentity>,
    },
    OpenDiff {
        worktree_path: String,
        expected_identity: Option<WorktreeIdentity>,
    },
    OpenPr {
        worktree_path: String,
        expected_identity: Option<WorktreeIdentity>,
    },
    KeepContestant {
        run_id: String,
        worktree_path: String,
    },
    RemoveRunRecord {
        run_id: String,
    },
    Close,
}

/// VCS metrics loaded off the main thread for one contestant's worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ContestantMetrics {
    stats: Option<DiffStats>,
    changed_files: Vec<String>,
    has_uncommitted: Option<bool>,
    /// False if the directory at `worktree_path` no longer matches the
    /// contestant's recorded filesystem identity (deleted or replaced).
    identity_matches: bool,
    /// Its host could not tell whether it is the contestant's. Keep asks again, and
    /// nothing else is to be done with it.
    not_told: bool,
    error: Option<String>,
}

impl Default for ContestantMetrics {
    fn default() -> Self {
        Self {
            stats: None,
            changed_files: Vec::new(),
            has_uncommitted: None,
            identity_matches: true,
            not_told: false,
            error: None,
        }
    }
}

type SideBySideRows = Vec<(Option<Row>, Option<Row>)>;

/// Loaded two-contestant comparison for one shared file.
#[derive(Clone, Debug)]
struct SharedFileDiff {
    file: String,
    left_index: usize,
    right_index: usize,
    left_label: String,
    right_label: String,
    rows: Result<SideBySideRows, String>,
}

pub struct FanOutView {
    runs: Vec<FanOutRun>,
    selected_run_id: Option<String>,
    /// Live status keyed by `(run_id, contestant_id)` or `worktree_path`.
    live: HashMap<String, ContestantLive>,
    /// VCS metrics keyed by `(run_id, worktree_path)`.
    metrics: HashMap<(String, String), ContestantMetrics>,
    manager: Arc<Mutex<WorktreeManager>>,
    /// herdr-core, for the numbers of contestants on SSH hosts.
    host_client: Option<tempest_hc::HcClient>,
    generation: u64,
    /// Optional side-by-side comparison of two contestants on a shared file.
    shared_diff: Option<SharedFileDiff>,
    diff_request: u64,
    scroll: ScrollHandle,
}

impl EventEmitter<FanOutViewEvent> for FanOutView {}

impl FanOutView {
    pub fn new(
        runs: Vec<FanOutRun>,
        selected_run_id: Option<String>,
        live: HashMap<String, ContestantLive>,
        manager: Arc<Mutex<WorktreeManager>>,
        host_client: Option<tempest_hc::HcClient>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_selected = selected_run_id
            .filter(|id| runs.iter().any(|r| r.id == *id))
            .or_else(|| runs.first().map(|r| r.id.clone()));
        let mut view = Self {
            runs,
            selected_run_id: initial_selected,
            live,
            metrics: HashMap::new(),
            manager,
            host_client,
            generation: 0,
            shared_diff: None,
            diff_request: 0,
            scroll: ScrollHandle::new(),
        };
        view.load_selected_run_metrics(cx);
        view
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn run_count(&self) -> usize {
        self.runs.len()
    }

    pub fn selected_run_id(&self) -> Option<&str> {
        self.selected_run_id.as_deref()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn metrics_loaded_count(&self) -> usize {
        let Some(run_id) = self.selected_run_id.as_deref() else {
            return 0;
        };
        self.metrics.keys().filter(|(rid, _)| rid == run_id).count()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn stats_for(&self, worktree_path: &str) -> Option<DiffStats> {
        let run_id = self.selected_run_id.as_deref()?;
        self.metrics.get(&(run_id.to_owned(), worktree_path.to_owned()))?.stats
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn live_status_for(&self, worktree_path: &str) -> Option<&ContestantLive> {
        self.live.get(worktree_path)
    }

    /// Select a specific run by id and load its diff metrics.
    pub fn select_run(&mut self, run_id: &str, cx: &mut Context<Self>) {
        if self.selected_run_id.as_deref() == Some(run_id) {
            return;
        }
        if self.runs.iter().any(|r| r.id == run_id) {
            self.selected_run_id = Some(run_id.to_owned());
            self.diff_request += 1;
            self.shared_diff = None;
            self.load_selected_run_metrics(cx);
            cx.emit(FanOutViewEvent::SelectedRunChanged);
            cx.notify();
        }
    }

    /// Update runs and live status from [`AppView`]. Runs on paint, so does no
    /// work when nothing has changed.
    pub fn sync(
        &mut self,
        runs: &[FanOutRun],
        live: HashMap<String, ContestantLive>,
        cx: &mut Context<Self>,
    ) {
        let runs_changed = self.runs != runs;
        let live_changed = self.live != live;
        let mut reload = false;
        if !runs_changed && !live_changed {
            return;
        }
        if live_changed {
            // If a worktree was deleted or listed since last sync, drop stale metrics for it.
            let was = std::mem::replace(&mut self.live, live);
            let is_there = |live: &HashMap<String, ContestantLive>, path: &str| {
                live.get(path).map(|state| {
                    (
                        state.worktree_exists,
                        state.listed,
                        state.host_repo.clone(),
                        state.host_branch.clone(),
                    )
                })
            };
            let changed = |path: &str| is_there(&was, path) != is_there(&self.live, path);
            reload = was.keys().chain(self.live.keys()).any(|path| changed(path));
            self.metrics.retain(|(_, path), _| !changed(path));
        }
        if runs_changed {
            self.runs = runs.to_vec();
            let valid_selected = self
                .selected_run_id
                .as_deref()
                .is_some_and(|id| self.runs.iter().any(|r| r.id == id));
            if !valid_selected {
                self.selected_run_id = self.runs.first().map(|r| r.id.clone());
                self.diff_request += 1;
                self.shared_diff = None;
            }
            let known_ids: HashSet<&str> = self.runs.iter().map(|r| r.id.as_str()).collect();
            self.metrics.retain(|(rid, _), _| known_ids.contains(rid.as_str()));
            reload = true;
        }
        if reload {
            // What is being loaded can be from before.
            self.generation += 1;
            self.load_selected_run_metrics(cx);
        }
        cx.notify();
    }

    /// Re-read diff stats and changed files for the selected run, and ask
    /// [`AppView`] to reload `fan-out-runs.json` so CLI runs appear immediately.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.diff_request += 1;
        if let Some(run_id) = self.selected_run_id.clone() {
            self.metrics.retain(|(rid, _), _| *rid != run_id);
        }
        self.shared_diff = None;
        self.load_selected_run_metrics(cx);
        cx.emit(FanOutViewEvent::RefreshRuns);
        cx.notify();
    }

    fn selected_run(&self) -> Option<&FanOutRun> {
        let id = self.selected_run_id.as_deref()?;
        self.runs.iter().find(|r| r.id == id)
    }

    fn load_selected_run_metrics(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.selected_run().cloned() else {
            return;
        };
        let generation = self.generation;
        let manager = self.manager.clone();
        let host_client = self.host_client.clone();
        let run_id = run.id.clone();
        let base_commit = run.base_commit.clone();
        let contestants_to_load: Vec<FanOutContestant> = run
            .contestants
            .iter()
            .filter(|c| {
                self.live.get(&c.worktree_path).is_none_or(|l| l.worktree_exists)
                    && !self.metrics.contains_key(&(run_id.clone(), c.worktree_path.clone()))
            })
            .cloned()
            .collect();
        let live = self.live.clone();
        if contestants_to_load.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let targets = manager.lock().sidebar_targets();
                    let mut out = Vec::new();
                    for contestant in contestants_to_load {
                        let wt_path = contestant.worktree_path.clone();
                        if let Some((machine, there)) =
                            tempest_core::hosts::parse_host_path(&wt_path)
                        {
                            // Counted by the host's own git.
                            let counted = match &host_client {
                                Some(client) => {
                                    let runner = tempest_control::placement::HcRunner {
                                        client: client.clone(),
                                        machine: machine.to_owned(),
                                    };
                                    let is_there =
                                        tempest_core::host_worktrees::is_there(&runner, there);
                                    if is_there == Ok(Some(false)) {
                                        let gone = ContestantMetrics {
                                            identity_matches: false,
                                            ..Default::default()
                                        };
                                        out.push((wt_path, gone));
                                        continue;
                                    }
                                    // Not what another clone has there by now.
                                    // One from before runs said which clone is
                                    // checked by the sidebar's, as Keep does.
                                    let listed_for =
                                        live.get(&wt_path).and_then(|l| l.host_repo.as_ref());
                                    let repo = contestant.host_repo.as_ref().or(listed_for);
                                    let found = match repo {
                                        Some(repo) => {
                                            tempest_core::host_worktrees::kept_contestant_at(
                                                &runner,
                                                repo,
                                                &contestant.branch_name,
                                                there,
                                            )
                                        }
                                        None => Ok(None),
                                    };
                                    if found == Ok(None) {
                                        let branch = &contestant.branch_name;
                                        let error = match repo {
                                            Some(_) => format!(
                                                "What is there now is another worktree, or does \
                                                 not have {branch} out."
                                            ),
                                            None => "It is not in the sidebar, and its run does \
                                                     not say which repository it is of."
                                                .to_owned(),
                                        };
                                        let other = ContestantMetrics {
                                            identity_matches: false,
                                            error: Some(error),
                                            ..Default::default()
                                        };
                                        out.push((wt_path, other));
                                        continue;
                                    }
                                    if let Err(error) = found {
                                        let not_told = ContestantMetrics {
                                            not_told: true,
                                            error: Some(error),
                                            ..Default::default()
                                        };
                                        out.push((wt_path, not_told));
                                        continue;
                                    }
                                    tempest_core::host_worktrees::changes_since(
                                        &runner,
                                        there,
                                        &base_commit,
                                    )
                                }
                                None => {
                                    let error =
                                        format!("{machine} cannot be reached without herdr-core");
                                    let not_told = ContestantMetrics {
                                        not_told: true,
                                        error: Some(error),
                                        ..Default::default()
                                    };
                                    out.push((wt_path, not_told));
                                    continue;
                                }
                            };
                            let metrics = match counted {
                                Ok(changes) => ContestantMetrics {
                                    stats: Some(changes.stats),
                                    changed_files: changes.changed_files,
                                    has_uncommitted: Some(changes.uncommitted),
                                    identity_matches: true,
                                    not_told: false,
                                    error: None,
                                },
                                Err(error) => ContestantMetrics {
                                    identity_matches: true,
                                    error: Some(error),
                                    ..Default::default()
                                },
                            };
                            out.push((wt_path, metrics));
                            continue;
                        }
                        if !contestant.worktree_matches_on_disk() {
                            out.push((
                                wt_path,
                                ContestantMetrics { identity_matches: false, ..Default::default() },
                            ));
                            continue;
                        }
                        let Some(target) = targets.iter().find(|t| t.worktree_path == wt_path)
                        else {
                            continue;
                        };
                        let stats = target.diff_stats_from(&base_commit);
                        let changed = target.changed_files_from(&base_commit);
                        let uncommitted = target.has_uncommitted_changes().ok();
                        let metrics = match (stats, changed) {
                            (Ok(stats), Ok(changed_files)) => ContestantMetrics {
                                stats: Some(stats),
                                changed_files,
                                has_uncommitted: uncommitted,
                                identity_matches: true,
                                not_told: false,
                                error: None,
                            },
                            (Err(err), _) | (_, Err(err)) => ContestantMetrics {
                                stats: None,
                                changed_files: Vec::new(),
                                has_uncommitted: uncommitted,
                                identity_matches: true,
                                not_told: false,
                                error: Some(err.0),
                            },
                        };
                        out.push((wt_path, metrics));
                    }
                    out
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                for (wt_path, metrics) in loaded {
                    this.metrics.insert((run_id.clone(), wt_path), metrics);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Load a side-by-side comparison of two contestants' versions of a shared file.
    fn open_shared_file_diff(
        &mut self,
        file: String,
        left_index: usize,
        right_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = self.selected_run() else {
            return;
        };
        let (Some(left), Some(right)) =
            (run.contestants.get(left_index), run.contestants.get(right_index))
        else {
            return;
        };
        let run_id = run.id.clone();
        let left_path = PathBuf::from(&left.worktree_path);
        let right_path = PathBuf::from(&right.worktree_path);
        let left_identity = left.worktree_identity.clone();
        let right_identity = right.worktree_identity.clone();
        let left_label = left.display_label();
        let right_label = right.display_label();
        self.diff_request += 1;
        let request = self.diff_request;
        let file_for_task = file.clone();

        cx.spawn(async move |this, cx| {
            let rows = cx
                .background_executor()
                .spawn(async move {
                    let (Some(left_id), Some(right_id)) = (left_identity, right_identity) else {
                        return Err(
                            "Cannot compare files: worktree identity was not recorded for this run."
                                .to_owned(),
                        );
                    };
                    let left_text =
                        read_worktree_file_for_diff_verified(&left_path, &left_id, &file_for_task)?;
                    let right_text = read_worktree_file_for_diff_verified(
                        &right_path,
                        &right_id,
                        &file_for_task,
                    )?;
                    let diff_rows = unified(&left_text, &right_text, CONTEXT);
                    Ok::<_, String>(side_by_side(&diff_rows))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.diff_request != request
                    || this.selected_run_id.as_deref() != Some(run_id.as_str())
                {
                    return;
                }
                this.shared_diff = Some(SharedFileDiff {
                    file,
                    left_index,
                    right_index,
                    left_label,
                    right_label,
                    rows,
                });
                cx.notify();
            });
        })
        .detach();
    }

    pub fn close_shared_diff(&mut self, cx: &mut Context<Self>) -> bool {
        self.diff_request += 1;
        if self.shared_diff.take().is_some() {
            cx.notify();
            return true;
        }
        false
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .h(px(44.))
            .flex_none()
            .px_4()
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
                    .child(
                        Icon::new(IconName::Columns2).with_size(px(16.)).text_color(theme::blue()),
                    )
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child("Agent Runs"),
                    ),
            )
            .child(div().flex_1())
            .child(
                Button::new("fan-out-new-run")
                    .primary()
                    .small()
                    .icon(IconName::Plus)
                    .label("New Run…")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(FanOutViewEvent::StartNewRun))),
            )
            .child(
                Button::new("fan-out-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RotateCw)
                    .tooltip("Refresh diff stats")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(
                Button::new("fan-out-close")
                    .ghost()
                    .small()
                    .icon(IconName::X)
                    .tooltip("Close (Esc)")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(FanOutViewEvent::Close))),
            )
            .into_any_element()
    }

    fn render_run_tabs(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.runs.is_empty() {
            return None;
        }
        let selected_id = self.selected_run_id.as_deref();
        let mut strip = div()
            .id("fan-out-run-tabs")
            .flex_none()
            .px_4()
            .py_2()
            .flex()
            .items_center()
            .gap_1p5()
            .overflow_x_scroll()
            .bg(theme::base())
            .border_b_1()
            .border_color(theme::surface0());
        for run in &self.runs {
            let active = selected_id == Some(run.id.as_str());
            let run_id = run.id.clone();
            strip = strip.child(
                div()
                    .id(SharedString::from(format!("fan-out-run-tab-{}", run.id)))
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(12.))
                    .border_1()
                    .border_color(if active { theme::blue() } else { theme::surface0() })
                    .bg(if active { theme::surface0() } else { theme::mantle() })
                    .text_color(if active { theme::text() } else { theme::subtext() })
                    .hover(|s| s.bg(theme::surface0()))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_run(&run_id, cx)))
                    .child(
                        div()
                            .font_weight(if active {
                                gpui_kit::FontWeight::SEMIBOLD
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .child(run.name.clone()),
                    )
                    .child(div().text_size(px(10.)).text_color(theme::overlay()).child(format!(
                        "{} · {}",
                        run.repo_name,
                        run.contestants.len()
                    ))),
            );
        }
        Some(strip.into_any_element())
    }

    fn render_contestant_card(
        &self,
        run: &FanOutRun,
        contestant: &FanOutContestant,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let live = self.live.get(&contestant.worktree_path);
        let metrics = self.metrics.get(&(run.id.clone(), contestant.worktree_path.clone()));
        let exists =
            live.is_none_or(|l| l.worktree_exists) && metrics.is_none_or(|m| m.identity_matches);
        // Require positive background identity verification before enabling
        // target actions so clicking during load cannot hit a replaced path.
        let verified_exists =
            live.is_none_or(|l| l.worktree_exists) && metrics.is_some_and(|m| m.identity_matches);
        let on_host = tempest_core::hosts::is_host_path(&contestant.worktree_path);
        // One on a host is opened by its folder in the sidebar.
        let can_open = verified_exists
            && metrics.is_some_and(|m| !m.not_told)
            && (!on_host || live.is_none_or(|l| l.listed));
        // One on a host is checked against its host's git when kept.
        let verified_for_keep =
            verified_exists && (contestant.worktree_identity.is_some() || on_host);
        let status = live.map(|l| l.status.clone()).unwrap_or_default();
        let checks = live.and_then(|l| l.checks_summary.clone());
        let kept = run.kept_worktree_path.as_deref() == Some(contestant.worktree_path.as_str());

        let (status_label, status_color) = status_badge_style(&status);
        let wt_path_agent = contestant.worktree_path.clone();
        let agent_id = contestant.agent_id.clone();
        let id_agent = contestant.worktree_identity.clone();
        let wt_path_diff = contestant.worktree_path.clone();
        let id_diff = contestant.worktree_identity.clone();
        let wt_path_pr = contestant.worktree_path.clone();
        let id_pr = contestant.worktree_identity.clone();
        let wt_path_keep = contestant.worktree_path.clone();
        let run_id_keep = run.id.clone();

        // Something is there, but it is not to be taken for the contestant's.
        let not_it = metrics.filter(|m| !m.identity_matches).and_then(|m| m.error.clone());
        let gone_label = if not_it.is_some() { "Not found" } else { "Deleted" };
        let stats_block = if !exists {
            div()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child(not_it.unwrap_or_else(|| "Worktree was deleted.".to_owned()))
                .into_any_element()
        } else if let Some(metrics) = metrics {
            if let Some(error) = &metrics.error {
                div()
                    .text_size(px(11.))
                    .text_color(theme::red())
                    .child(error.clone())
                    .into_any_element()
            } else if let Some(stats) = metrics.stats {
                let mut block = div().flex().flex_col().gap_1p5();
                let mut counts = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .child(
                        div()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::green())
                            .child(format!("+{}", stats.additions)),
                    )
                    .child(
                        div()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::red())
                            .child(format!("−{}", stats.deletions)),
                    )
                    .child(div().text_color(theme::subtext()).child(format!(
                        "{} file{}",
                        stats.files_changed,
                        if stats.files_changed == 1 { "" } else { "s" }
                    )));
                if metrics.has_uncommitted == Some(true) {
                    counts = counts.child(pill("Uncommitted", theme::yellow()));
                }
                block = block.child(counts);
                if !metrics.changed_files.is_empty() {
                    let mut file_list = div()
                        .id(SharedString::from(format!("fan-out-files-{index}")))
                        .max_h(px(140.))
                        .overflow_y_scroll()
                        .p_2()
                        .rounded_md()
                        .bg(theme::crust())
                        .flex()
                        .flex_col()
                        .gap_0p5();
                    for file in metrics.changed_files.iter().take(25) {
                        file_list = file_list.child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::subtext1())
                                .truncate()
                                .child(file.clone()),
                        );
                    }
                    if metrics.changed_files.len() > 25 {
                        file_list = file_list.child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme::overlay())
                                .child(format!("+{} more", metrics.changed_files.len() - 25)),
                        );
                    }
                    block = block.child(file_list);
                }
                block.into_any_element()
            } else {
                div()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("No changes yet.")
                    .into_any_element()
            }
        } else {
            div()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child("Reading diff…")
                .into_any_element()
        };

        let include_block = run.has_any_include_activity().then(|| {
            let not_copied = run.uncopied_include_files(index);
            let mut block = div()
                .id(SharedString::from(format!("fan-out-include-{index}")))
                .debug_selector(move || format!("fan-out-include-{index}"))
                .p_2()
                .rounded_md()
                .bg(theme::crust())
                .border_1()
                .border_color(if not_copied.is_empty() {
                    theme::surface0()
                } else {
                    theme::yellow().opacity(0.65)
                })
                .flex()
                .flex_col()
                .gap_1();

            if !not_copied.is_empty() {
                let items: Vec<String> = not_copied
                    .iter()
                    .map(|item| match &item.reason {
                        Some(reason) => format!("{} ({reason})", item.path),
                        None => item.path.clone(),
                    })
                    .collect();
                block = block.child(
                    div()
                        .id(SharedString::from(format!("fan-out-include-missing-{index}")))
                        .debug_selector(move || format!("fan-out-include-missing-{index}"))
                        .p_1p5()
                        .rounded_sm()
                        .bg(theme::yellow().opacity(0.14))
                        .text_size(px(11.))
                        .text_color(theme::yellow())
                        .child(format!(
                            "Not copied here (copied into other contestants): {}",
                            items.join(", ")
                        )),
                );
            }

            match &contestant.worktree_include {
                Some(report) if !report.is_empty() => {
                    if !report.copied.is_empty() {
                        let shown: Vec<&str> =
                            report.copied.iter().take(8).map(String::as_str).collect();
                        let mut summary = shown.join(", ");
                        if report.copied.len() > shown.len() {
                            summary.push_str(&format!(
                                ", +{} more",
                                report.copied.len() - shown.len()
                            ));
                        }
                        block = block.child(
                            div().text_size(px(11.)).text_color(theme::subtext1()).child(format!(
                                ".worktreeinclude copied ({}): {summary}",
                                report.copied.len()
                            )),
                        );
                    } else {
                        block = block.child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(".worktreeinclude copied: none"),
                        );
                    }
                    let total_skipped = report.total_skipped();
                    if total_skipped > 0 {
                        for entry in report.skipped.iter().take(6) {
                            block = block.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::yellow())
                                    .child(format!("Skipped {}: {}", entry.path, entry.reason)),
                            );
                        }
                        if total_skipped > 6 {
                            block = block.child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(theme::overlay())
                                    .child(format!("+{} more skipped", total_skipped - 6)),
                            );
                        }
                    }
                    if let Some(limit) = &report.limit_reached {
                        block = block.child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::yellow())
                                .child(format!("Stopped: {limit}")),
                        );
                    }
                }
                _ => {
                    block = block.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(".worktreeinclude: no files copied"),
                    );
                }
            }
            block.into_any_element()
        });

        div()
            .id(SharedString::from(format!("fan-out-card-{index}")))
            .debug_selector(move || format!("fan-out-card-{index}"))
            .flex_1()
            .min_w(px(280.))
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(if kept { theme::green() } else { theme::surface0() })
            .bg(theme::mantle())
            .when(!exists, |card| card.opacity(0.65))
            .flex()
            .flex_col()
            .gap_3()
            // Top header: agent + model + status
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .child(
                                Icon::new(IconName::Bot)
                                    .with_size(px(14.))
                                    .text_color(theme::blue()),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme::text())
                                    .truncate()
                                    .child(contestant.display_label()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .flex_none()
                            .when(kept, |row| row.child(pill("Kept", theme::green())))
                            .when(!exists, |row| row.child(pill(gone_label, theme::overlay())))
                            .when(exists, |row| row.child(status_pill(status_label, status_color))),
                    ),
            )
            // Worktree & branch subtitle
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(Icon::new(IconName::GitBranch).with_size(px(11.)))
                    .child(div().truncate().child(contestant.branch_name.clone())),
            )
            // Errors from prepare or launch if any
            .children(contestant.launch_error.as_ref().map(|err| {
                div()
                    .p_2()
                    .rounded_md()
                    .bg(theme::red().opacity(0.12))
                    .text_size(px(11.))
                    .text_color(theme::red())
                    .child(format!("Launch failed: {}", display_error_text(err)))
            }))
            .children(contestant.prepare_error.as_ref().map(|err| {
                div()
                    .p_2()
                    .rounded_md()
                    .bg(theme::yellow().opacity(0.12))
                    .text_size(px(11.))
                    .text_color(theme::yellow())
                    .child(display_error_text(err))
            }))
            // .worktreeinclude copied/skipped report & sibling discrepancy callout
            .children(include_block)
            // Diff stats & changed files
            .child(stats_block)
            // Cheaply known PR checks (only when present; never invented)
            .children(checks.map(|summary| {
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(Icon::new(IconName::Check).with_size(px(11.)).text_color(theme::blue()))
                    .child(summary)
            }))
            .child(div().flex_1())
            // Actions
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme::surface0())
                    .child(
                        Button::new(SharedString::from(format!("fan-out-goto-{index}")))
                            .debug_selector(move || format!("fan-out-goto-{index}"))
                            .ghost()
                            .small()
                            .icon(IconName::Bot)
                            .label("Agent")
                            .disabled(!can_open)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(FanOutViewEvent::GoToAgent {
                                    worktree_path: wt_path_agent.clone(),
                                    agent_id: agent_id.clone(),
                                    expected_identity: id_agent.clone(),
                                });
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("fan-out-diff-{index}")))
                            .debug_selector(move || format!("fan-out-diff-{index}"))
                            .ghost()
                            .small()
                            .icon(IconName::FileDiff)
                            .label("Diff")
                            .disabled(!can_open)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(FanOutViewEvent::OpenDiff {
                                    worktree_path: wt_path_diff.clone(),
                                    expected_identity: id_diff.clone(),
                                });
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("fan-out-pr-{index}")))
                            .debug_selector(move || format!("fan-out-pr-{index}"))
                            .ghost()
                            .small()
                            .icon(IconName::GitPullRequest)
                            .label("Open PR")
                            .disabled(!verified_exists || on_host)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(FanOutViewEvent::OpenPr {
                                    worktree_path: wt_path_pr.clone(),
                                    expected_identity: id_pr.clone(),
                                });
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new(SharedString::from(format!("fan-out-keep-{index}")))
                            .debug_selector(move || format!("fan-out-keep-{index}"))
                            .primary()
                            .small()
                            .icon(IconName::Check)
                            .label("Keep this one")
                            .disabled(!verified_for_keep)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(FanOutViewEvent::KeepContestant {
                                    run_id: run_id_keep.clone(),
                                    worktree_path: wt_path_keep.clone(),
                                });
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_shared_files(&self, run: &FanOutRun, cx: &mut Context<Self>) -> Option<AnyElement> {
        let per_contestant: Vec<Vec<String>> = run
            .contestants
            .iter()
            .map(|c| {
                let metrics = self.metrics.get(&(run.id.clone(), c.worktree_path.clone()));
                let exists = self.live.get(&c.worktree_path).is_none_or(|l| l.worktree_exists)
                    && metrics.is_none_or(|m| m.identity_matches);
                // Side by side reads files here: not those on a host.
                if !exists || tempest_core::hosts::is_host_path(&c.worktree_path) {
                    return Vec::new();
                }
                metrics.map(|m| m.changed_files.clone()).unwrap_or_default()
            })
            .collect();
        let shared = shared_changed_files(&per_contestant);
        if shared.is_empty() && self.shared_diff.is_none() {
            return None;
        }
        let mut section = div()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme::surface0())
            .bg(theme::mantle())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(format!("Compare shared files side by side ({})", shared.len())),
                    )
                    .children(self.shared_diff.as_ref().map(|_| {
                        Button::new("fan-out-close-shared-diff")
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .label("Hide diff")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_shared_diff(cx);
                            }))
                    })),
            );

        if !shared.is_empty() {
            let mut pills = div().flex().flex_wrap().gap_1p5();
            let active_file = self.shared_diff.as_ref().map(|d| d.file.as_str());
            for (idx, (file, indices)) in shared.iter().enumerate() {
                let left_idx = indices[0];
                let right_idx = indices[1];
                let selected = active_file == Some(file.as_str());
                let file_click = file.clone();
                pills = pills.child(
                    div()
                        .id(SharedString::from(format!("fan-out-shared-{idx}")))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .text_size(px(11.))
                        .border_1()
                        .border_color(if selected { theme::blue() } else { theme::surface1() })
                        .bg(if selected { theme::surface0() } else { theme::crust() })
                        .text_color(if selected { theme::text() } else { theme::subtext1() })
                        .hover(|s| s.bg(theme::surface0()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_shared_file_diff(file_click.clone(), left_idx, right_idx, cx);
                        }))
                        .child(file.clone()),
                );
            }
            section = section.child(pills);
        }

        if let Some(diff) = &self.shared_diff {
            let matching_indices = shared
                .iter()
                .find(|(file, _)| file == &diff.file)
                .map(|(_, indices)| indices.clone())
                .unwrap_or_default();
            let mut pair_header = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .text_size(px(11.))
                .text_color(theme::subtext())
                .child(div().flex_1().child(format!("Left: {}", diff.left_label)))
                .child(div().flex_1().child(format!("Right: {}", diff.right_label)));
            if matching_indices.len() > 2 {
                let mut switcher = div().flex().items_center().gap_1();
                for &idx in &matching_indices {
                    if idx == diff.left_index || idx == diff.right_index {
                        continue;
                    }
                    let Some(alt) = run.contestants.get(idx) else {
                        continue;
                    };
                    let file_click = diff.file.clone();
                    let left_keep = diff.left_index;
                    switcher = switcher.child(
                        Button::new(SharedString::from(format!("fan-out-diff-swap-{idx}")))
                            .ghost()
                            .xsmall()
                            .label(format!("vs {}", alt.display_label()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_shared_file_diff(file_click.clone(), left_keep, idx, cx);
                            })),
                    );
                }
                pair_header = pair_header.child(switcher);
            }

            let diff_body = match &diff.rows {
                Err(err) => div()
                    .p_2()
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .child(err.clone())
                    .into_any_element(),
                Ok(pairs) if pairs.is_empty() => div()
                    .p_2()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Both contestants produced identical file contents.")
                    .into_any_element(),
                Ok(pairs) => {
                    let mut table = div()
                        .id("fan-out-shared-diff-rows")
                        .max_h(px(360.))
                        .overflow_y_scroll()
                        .rounded_md()
                        .bg(theme::crust())
                        .p_2()
                        .font_family(tempest_ui::theme::mono_font())
                        .text_size(px(11.))
                        .flex()
                        .flex_col();
                    for (left, right) in pairs.iter().take(400) {
                        table = table.child(
                            div()
                                .flex()
                                .w_full()
                                .gap_2()
                                .child(render_diff_cell(left.as_ref()))
                                .child(render_diff_cell(right.as_ref())),
                        );
                    }
                    if pairs.len() > 400 {
                        table =
                            table.child(div().pt_1().text_color(theme::overlay()).child(format!(
                                "… {} more rows (open full diff in Git view)",
                                pairs.len() - 400
                            )));
                    }
                    table.into_any_element()
                }
            };
            section = section.child(pair_header).child(diff_body);
        }

        Some(section.into_any_element())
    }
}

impl Render for FanOutView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.selected_run() {
            None => div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .p_8()
                .child(Icon::new(IconName::Columns2).with_size(px(28.)).text_color(theme::overlay()))
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child("No multi-agent runs yet"),
                )
                .child(
                    div()
                        .max_w(px(420.))
                        .text_size(px(12.))
                        .text_color(theme::subtext())
                        .child(
                            "Send one prompt to two to five agents in parallel worktrees from the same base commit, then compare their changes side by side.",
                        ),
                )
                .child(
                    Button::new("fan-out-empty-new")
                        .primary()
                        .icon(IconName::Plus)
                        .label("Run with Several Agents…")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(FanOutViewEvent::StartNewRun))),
                )
                .into_any_element(),
            Some(run) => {
                let run_id_remove = run.id.clone();
                let mut cards = div()
                    .id("fan-out-contestant-cards")
                    .flex()
                    .flex_wrap()
                    .items_stretch()
                    .gap_3();
                for (index, contestant) in run.contestants.iter().enumerate() {
                    cards = cards.child(self.render_contestant_card(run, contestant, index, cx));
                }

                let summary = div()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme::surface0())
                    .bg(theme::mantle())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(14.))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(theme::text())
                                            .child(run.name.clone()),
                                    )
                                    .child(pill(
                                        format!(
                                            "{} · {} ({})",
                                            run.repo_name,
                                            run.base_label,
                                            run.short_base_commit()
                                        ),
                                        theme::blue(),
                                    )),
                            )
                            .child(
                                Button::new("fan-out-remove-record")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Trash)
                                    .tooltip("Remove from run history (keeps worktrees on disk)")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(FanOutViewEvent::RemoveRunRecord {
                                            run_id: run_id_remove.clone(),
                                        });
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .max_h(px(100.))
                            .id("fan-out-prompt-preview")
                            .overflow_y_scroll()
                            .text_size(px(12.))
                            .text_color(theme::subtext1())
                            .child(run.prompt.clone()),
                    );

                div()
                    .id("fan-out-body")
                    .flex_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(summary)
                    .child(cards)
                    .children(self.render_shared_files(run, cx))
                    .into_any_element()
            }
        };

        div()
            .id("fan-out-view")
            .size_full()
            .bg(theme::base())
            .flex()
            .flex_col()
            .child(self.render_header(cx))
            .children(self.render_run_tabs(cx))
            .child(content)
    }
}

fn status_badge_style(status: &ContestantStatus) -> (&'static str, Hsla) {
    match status {
        ContestantStatus::NeedsInput => ("Needs input", theme::red()),
        ContestantStatus::Working => ("Working", theme::green()),
        ContestantStatus::Done => ("Done", theme::blue()),
        ContestantStatus::Idle => ("Idle", theme::overlay()),
        ContestantStatus::NotRunning => ("Not running", theme::overlay()),
    }
}

fn status_pill(label: &'static str, colour: Hsla) -> gpui_kit::Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(colour.opacity(0.15))
        .text_size(px(10.))
        .text_color(colour)
        .child(div().size(px(6.)).rounded_full().bg(colour))
        .child(label)
}

fn pill(label: impl Into<SharedString>, colour: Hsla) -> gpui_kit::Div {
    div()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .bg(colour.opacity(0.15))
        .text_size(px(10.))
        .text_color(colour)
        .child(label.into())
}

fn render_diff_cell(row: Option<&Row>) -> AnyElement {
    let Some(row) = row else {
        return div().flex_1().min_w_0().bg(theme::surface0().opacity(0.25)).into_any_element();
    };
    let (bg, fg, prefix) = match row.kind {
        RowKind::Added => (theme::green().opacity(0.14), theme::green(), "+"),
        RowKind::Removed => (theme::red().opacity(0.14), theme::red(), "-"),
        RowKind::Context => (gpui_kit::transparent_black(), theme::subtext1(), " "),
        RowKind::Gap => (theme::surface0().opacity(0.4), theme::overlay(), "…"),
    };
    let line_no = row
        .old_line
        .or(row.new_line)
        .map(|n| format!("{n:>4} "))
        .unwrap_or_else(|| "     ".to_owned());
    div()
        .flex_1()
        .min_w_0()
        .px_1()
        .bg(bg)
        .text_color(fg)
        .truncate()
        .child(format!("{line_no}{prefix} {}", row.text))
        .into_any_element()
}

/// Scrub secrets and terminal control characters before rendering a contestant's
/// `launch_error` or `prepare_error` in the Agent Runs panel.
fn display_error_text(err: &str) -> String {
    tempest_core::redact::without_secrets_in_plain_output(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contestant_error_display_redacts_legacy_credentials_and_escapes() {
        let raw = "lost the line: https://build:demo-pass@forge.test/app.git?token=q-sec\x1b[31m";
        let shown = display_error_text(raw);
        assert!(!shown.contains("demo-pass"), "{shown}");
        assert!(!shown.contains("q-sec"), "{shown}");
        assert!(!shown.contains('\x1b'), "{shown:?}");
        assert_eq!(shown, "lost the line: https://…@forge.test/app.git?…");
    }
}
