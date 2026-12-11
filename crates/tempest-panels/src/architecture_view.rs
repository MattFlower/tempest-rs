//! Architecture: a repository's module policy (`.tempest/architecture.toml`),
//! the debt it froze (`.tempest/ratchet.json`), the Gardener's candidate
//! queue, and the two-minute review of a Gardener worktree that survived.
//!
//! Every job is `tempest_core::arch::workbench`, run on the background
//! executor. Nothing is written until the owner presses a button for it:
//! bootstrapping proposes a policy in a dry run, and only "Confirm & Freeze
//! Ratchet" writes it. A garden run keeps going when the screen closes; its
//! progress is kept per repository and picked up when the screen opens again.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::{Disableable, Icon, Selectable as _, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, EventEmitter, Hsla, ObjectFit, ScrollHandle, SharedString, Task, Window,
    div, img, px,
};
use parking_lot::Mutex;
use tempest_core::arch::check::Violation;
use tempest_core::arch::config::{ArchitectureConfig, EdgeKind, ModuleSpec};
use tempest_core::arch::gardener::{
    GardenRunReport, GardenStage, SurvivorDetails, SurvivorSummary,
};
use tempest_core::arch::scan::{ArchCandidate, Signal};
use tempest_core::arch::workbench;
use tempest_core::change_review::page::{asked_about, serious_if_left, written_at};
use tempest_core::change_review::{Finding, Harm};
use tempest_core::config::Paths;
use tempest_ui::mermaid_render::{DiagramZoom, render_mermaid_inline};
use tempest_ui::theme;

/// The dependency graph's box: how tall it may grow before it scrolls, and
/// the padding around the graph inside it.
const DIAGRAM_MIN_H: f32 = 160.;
const DIAGRAM_MAX_H: f32 = 560.;
const DIAGRAM_PADDING: f32 = 24.;

const POLL_RUNNING: Duration = Duration::from_millis(700);
/// How long the policy editor must be still before its preview is measured.
pub const PREVIEW_DELAY: Duration = Duration::from_millis(400);

/// Events emitted from [`ArchitectureView`] back to `AppView`.
#[derive(Clone, Debug, PartialEq)]
pub enum ArchitectureViewEvent {
    /// Open `path` (relative to `worktree`) in the editor at `line`.
    OpenFile {
        worktree: String,
        path: String,
        line: Option<u32>,
    },
    /// Switch to a worktree (a survivor the owner wants to look at by hand).
    OpenWorktree(String),
    /// Gardener worktrees were made or removed: list the worktrees again.
    WorktreesChanged,
    /// Apply or Dismiss of the survivor at `tree` ended. On success its
    /// worktree is gone. Sent even if the screen closed meanwhile.
    SurvivorFinished {
        tree: String,
        outcome: Result<String, String>,
    },
    /// Show the dependency graph in a window of its own, where it can be
    /// zoomed and panned: `title`, Mermaid source.
    PopOutDiagram {
        title: String,
        mermaid: String,
    },
    Close,
}

// ---------------------------------------------------------------------------
// What the screen shows, gathered off the main thread.
// ---------------------------------------------------------------------------

/// One violation as the health bar lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViolationRow {
    pub kind: &'static str,
    pub file: String,
    pub line: usize,
    pub summary: String,
    pub remediation: String,
}

impl ViolationRow {
    fn from_violation(v: &Violation) -> Self {
        match v {
            Violation::Edge { edge, line, module, remediation } => Self {
                kind: match edge.kind {
                    EdgeKind::Layer => "Boundary",
                    EdgeKind::DeepImport => "Entrypoint",
                },
                file: edge.from_file.clone(),
                line: *line,
                summary: match edge.kind {
                    EdgeKind::Layer => {
                        format!("Imports {} ({module} does not allow it)", edge.to_file)
                    }
                    EdgeKind::DeepImport => {
                        format!("Imports {} past {module}'s entrypoints", edge.to_file)
                    }
                },
                remediation: remediation.clone(),
            },
            Violation::Cycle { component, via, remediation } => Self {
                kind: "Cycle",
                file: via.from_file.clone(),
                line: via.line,
                summary: format!(
                    "New cycle through {} ({} internal edges)",
                    component.members.iter().cloned().collect::<Vec<_>>().join(", "),
                    component.max_edges
                ),
                remediation: remediation.clone(),
            },
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HealthSummary {
    pub violations: Vec<ViolationRow>,
    /// Tightening would remove allowances that no longer occur.
    pub can_tighten: bool,
    pub legacy_edges: usize,
    pub legacy_cycles: usize,
    pub max_open_worktrees: usize,
    pub open_worktrees: usize,
    pub survivors: Vec<SurvivorSummary>,
    /// The days of history hotspot churn is counted over.
    pub hotspot_window_days: usize,
}

impl From<workbench::Health> for HealthSummary {
    fn from(h: workbench::Health) -> Self {
        Self {
            violations: h.report.violations.iter().map(ViolationRow::from_violation).collect(),
            can_tighten: h.report.stale_ratchet,
            legacy_edges: h.legacy_edges,
            legacy_cycles: h.legacy_cycles,
            max_open_worktrees: h.max_open_worktrees,
            open_worktrees: h.gardening.open,
            survivors: h.gardening.survivors,
            hotspot_window_days: h.hotspot_window_days,
        }
    }
}

/// A dry-run policy, as `tempest arch init --dry-run` proposes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proposal {
    pub architecture_toml: String,
    pub mermaid: Option<String>,
    pub files: usize,
    pub legacy_edges: usize,
    pub legacy_cycles: usize,
    pub refinement: String,
    /// The policy files' state when proposed: confirming refuses to write
    /// over a policy or ratchet that changed since.
    pub state: String,
}

/// What an edited policy would freeze today, and its diagram.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Measured {
    pub legacy_edges: usize,
    pub legacy_cycles: usize,
    pub mermaid: String,
}

/// The jobs, so tests can stand in for the repository and the agents.
/// Every method runs on a background thread.
pub trait ArchBackend: Send + Sync + 'static {
    fn configured(&self, root: &Path) -> bool;
    fn health(&self, root: &Path) -> Result<HealthSummary, String>;
    /// The Gardener's queue, or None while trunk has no policy to work from.
    fn candidates(&self, root: &Path) -> Result<Option<Vec<ArchCandidate>>, String>;
    fn propose(&self, root: &Path, refine: bool) -> Result<Proposal, String>;
    /// What `toml` would freeze, for the preview.
    fn measure(&self, root: &Path, toml: &str) -> Result<Measured, String>;
    /// Write the policy and freeze the ratchet, unless the policy files are
    /// no longer in `state`. Answers the frozen counts.
    fn confirm(&self, root: &Path, toml: &str, state: &str) -> Result<(usize, usize), String>;
    fn tighten(&self, root: &Path) -> Result<(usize, usize), String>;
    fn dismiss_candidate(&self, root: &Path, candidate: &ArchCandidate) -> Result<(), String>;
    fn garden(
        &self,
        root: &Path,
        only: Option<(&str, &str)>,
        max: usize,
        progress: &dyn Fn(GardenStage),
    ) -> Result<Vec<GardenRunReport>, String>;
    fn survivor(&self, tree: &Path) -> Result<SurvivorDetails, String>;
    /// Apply or dismiss a survivor. Answers what to tell the owner.
    fn finish(&self, tree: &Path, apply: bool) -> Result<String, String>;
}

/// The real jobs: `tempest_core::arch::workbench` with the app's data folder.
pub struct CoreBackend {
    pub paths: Paths,
}

impl ArchBackend for CoreBackend {
    fn configured(&self, root: &Path) -> bool {
        workbench::configured(root)
    }
    fn health(&self, root: &Path) -> Result<HealthSummary, String> {
        workbench::health(root, &self.paths).map(Into::into)
    }
    fn candidates(&self, root: &Path) -> Result<Option<Vec<ArchCandidate>>, String> {
        workbench::candidates(root, &self.paths)
    }
    fn propose(&self, root: &Path, refine: bool) -> Result<Proposal, String> {
        let workbench::Proposed { report: r, state } =
            workbench::propose(root, &self.paths, refine)?;
        Ok(Proposal {
            architecture_toml: r.architecture_toml,
            mermaid: r.mermaid,
            files: r.files,
            legacy_edges: r.legacy_edges,
            legacy_cycles: r.legacy_cycles,
            refinement: r.refinement,
            state,
        })
    }
    fn measure(&self, root: &Path, toml: &str) -> Result<Measured, String> {
        let (debt, mermaid) = workbench::measure(root, &self.paths, toml)?;
        Ok(Measured {
            legacy_edges: debt.allowed_legacy_edges.len(),
            legacy_cycles: debt.allowed_legacy_sccs.len(),
            mermaid,
        })
    }
    fn confirm(&self, root: &Path, toml: &str, state: &str) -> Result<(usize, usize), String> {
        workbench::confirm(root, &self.paths, toml, state)
            .map(|r| (r.allowed_legacy_edges.len(), r.allowed_legacy_sccs.len()))
    }
    fn tighten(&self, root: &Path) -> Result<(usize, usize), String> {
        workbench::tighten(root, &self.paths)
            .map(|r| (r.allowed_legacy_edges.len(), r.allowed_legacy_sccs.len()))
    }
    fn dismiss_candidate(&self, root: &Path, candidate: &ArchCandidate) -> Result<(), String> {
        workbench::dismiss_candidate(root, candidate)
    }
    fn garden(
        &self,
        root: &Path,
        only: Option<(&str, &str)>,
        max: usize,
        progress: &dyn Fn(GardenStage),
    ) -> Result<Vec<GardenRunReport>, String> {
        workbench::garden(root, &self.paths, only, max, progress)
    }
    fn survivor(&self, tree: &Path) -> Result<SurvivorDetails, String> {
        workbench::survivor(tree, &self.paths)
    }
    fn finish(&self, tree: &Path, apply: bool) -> Result<String, String> {
        let r = workbench::finish(tree, &self.paths, apply)?;
        Ok(match (apply, r.commit) {
            (true, Some(commit)) => {
                format!("Applied as {} and removed the worktree.", &commit[..commit.len().min(10)])
            }
            (true, None) => "Applied and removed the worktree.".to_owned(),
            (false, _) => {
                "Dismissed: the worktree is removed and the candidate will not come back."
                    .to_owned()
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Garden runs outlive the screen.
// ---------------------------------------------------------------------------

/// A garden run for one repository, shared with the thread doing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GardenRun {
    pub stage: GardenStage,
    /// Set when the run has ended: a line per candidate, or why it failed.
    pub finished: Option<Result<Vec<String>, String>>,
}

static GARDEN_RUNS: LazyLock<Mutex<HashMap<String, GardenRun>>> = LazyLock::new(Mutex::default);

/// Bumped when a garden run starts or ends, so every open Architecture
/// screen (not only the one that started it) picks it up.
#[derive(Default)]
struct GardenSignal(u64);
impl gpui_kit::Global for GardenSignal {}

fn signal_garden(cx: &mut gpui_kit::App) {
    cx.default_global::<GardenSignal>();
    cx.update_global::<GardenSignal, _>(|signal, _| signal.0 += 1);
}

/// The garden run for `root`, if one is going or has ended unseen.
pub fn garden_run(root: &str) -> Option<GardenRun> {
    GARDEN_RUNS.lock().get(root).cloned()
}

/// What happened to one candidate, in a line.
pub fn garden_outcome(r: &GardenRunReport) -> String {
    let what = match r.status.as_str() {
        "survived" => "survived all five gates and waits for review",
        "discarded" => "was discarded",
        "capacity" => "waits: every gardening slot is taken",
        "cooldown" => "is cooling down",
        "SkipIntentional" => "is intentional, as written",
        "Drop" => "was dropped as coincidental",
        "DeferredContractOrSize" => "was deferred (public contract or too large)",
        "triage_invalid" => "could not be triaged",
        "error" => "failed",
        other => other,
    };
    // One line per candidate, whatever its subject (paths) or detail hold.
    let subject = r.candidate.subject.replace('\r', "\\r").replace('\n', "\\n");
    let detail = r.detail.split_whitespace().collect::<Vec<_>>().join(" ");
    if detail.is_empty() || r.status == "survived" {
        format!("{subject} {what}.")
    } else {
        format!("{subject} {what}: {detail}")
    }
}

/// The stages a run goes through, as the progress bar names them.
const STAGES: [&str; 6] = ["Scanning", "Triage", "Worktree", "Build", "Gates 1–4", "Gate 5"];

/// The stage on the progress bar, or none between candidates of a sweep
/// (one has ended, however far it got, and the next has not begun).
fn stage_index(stage: &GardenStage) -> Option<usize> {
    match stage {
        GardenStage::Scanning => Some(0),
        GardenStage::Triage { .. } => Some(1),
        GardenStage::Worktree { .. } => Some(2),
        GardenStage::Building { .. } => Some(3),
        GardenStage::Gates { .. } => Some(4),
        GardenStage::Review { .. } => Some(5),
        GardenStage::Finished { .. } => None,
    }
}

fn stage_subject(stage: &GardenStage) -> Option<&str> {
    match stage {
        GardenStage::Scanning => None,
        GardenStage::Triage { subject }
        | GardenStage::Worktree { subject }
        | GardenStage::Building { subject }
        | GardenStage::Gates { subject }
        | GardenStage::Review { subject }
        | GardenStage::Finished { subject, .. } => Some(subject),
    }
}

// ---------------------------------------------------------------------------
// The view.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

enum Diagram {
    None,
    Loading,
    Ready { image: Arc<gpui_kit::Image>, width: f32, height: f32 },
    Failed(String),
}

struct ProposalPage {
    proposal: Proposal,
    /// The policy as the owner has it now: the proposal, edited.
    toml: String,
    /// The editor's text parsed, kept current as the owner edits it.
    modules: Result<Vec<ModuleSpec>, String>,
    /// A policy exists already and confirming replaces it.
    replaces: bool,
    /// The policy text the counts and diagram describe. Confirming waits
    /// until it is `toml`, so the baseline frozen is the one shown.
    measured: String,
    /// Why the edited policy could not be measured.
    preview_error: Option<String>,
}

struct SurvivorPage {
    tree: String,
    details: Load<Box<SurvivorDetails>>,
    /// Whether the verified moves and path-only import edits are expanded.
    mechanical_open: bool,
}

enum Page {
    /// Finding out whether the repository has a policy.
    Checking,
    /// No policy yet: offer to bootstrap one.
    Uninitialized,
    /// A dry run is proposing a policy.
    Proposing {
        refine: bool,
    },
    Proposal(Box<ProposalPage>),
    Dashboard,
    Survivor(Box<SurvivorPage>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Busy {
    Confirming,
    Tightening,
    Dismissing(String),
    Applying,
    DismissingSurvivor,
}

pub struct ArchitectureView {
    backend: Arc<dyn ArchBackend>,
    root: String,
    /// The repository's primary checkout: garden runs are kept under it,
    /// whichever of its worktrees started them.
    repo: String,
    page: Page,
    configured: bool,
    health: Load<HealthSummary>,
    candidates: Load<Vec<ArchCandidate>>,
    /// The last scan found no policy at trunk (one written here is not
    /// committed and merged yet), so the Gardener has no queue.
    no_policy_at_trunk: bool,
    busy: Option<Busy>,
    notice: Option<String>,
    error: Option<String>,
    editor: gpui_kit::Entity<TextareaState>,
    diagram: Diagram,
    diagram_task: Option<Task<()>>,
    diagram_zoom: DiagramZoom,
    diagram_scroll: ScrollHandle,
    /// Text for the editor, set at the next paint (that has a window).
    pending_text: Option<String>,
    /// Bumped whenever the root or page changes, so stale loads are dropped.
    generation: u64,
    /// Bumped by each re-scan, so an older scan finishing last is dropped.
    scan_seq: u64,
    /// Candidates dismissed here, kept out of scans that read the cooldown
    /// before the dismissal was written.
    dismissed: HashSet<(String, String)>,
    preview_task: Option<Task<()>>,
    polling: bool,
    scroll: ScrollHandle,
}

impl EventEmitter<ArchitectureViewEvent> for ArchitectureView {}

fn short_name(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

fn signal_label(signal: Signal) -> (&'static str, Hsla) {
    match signal {
        Signal::DeleteDead => ("Delete dead", theme::red()),
        Signal::BreakRatchetEdge => ("Break ratchet edge", theme::yellow()),
        Signal::ExtractSharedContract => ("Extract shared contract", theme::mauve()),
    }
}

fn pill(text: impl Into<SharedString>, color: Hsla) -> gpui_kit::Div {
    div()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .bg(color.opacity(0.16))
        .text_size(px(10.))
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(color)
        .child(text.into())
}

fn section_title(text: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .text_size(px(11.))
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(theme::overlay())
        .child(text.into())
}

fn card() -> gpui_kit::Div {
    div()
        .p_3()
        .rounded_md()
        .bg(theme::mantle())
        .border_1()
        .border_color(theme::surface0())
        .flex()
        .flex_col()
        .gap_2()
}

impl ArchitectureView {
    /// The screen for the worktree `root` of the repository `repo`.
    pub fn new(
        paths: Paths,
        root: String,
        repo: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_backend(Arc::new(CoreBackend { paths }), root, repo, window, cx)
    }

    pub fn with_backend(
        backend: Arc<dyn ArchBackend>,
        root: String,
        repo: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| TextareaState::new(window, cx));
        cx.subscribe(&editor, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.reparse(cx);
            }
        })
        .detach();
        cx.observe_global::<GardenSignal>(|this, cx| {
            this.watch_garden(cx);
            // A run another screen started or collected changes our lists too.
            if !this.gardening() && this.configured && matches!(this.page, Page::Dashboard) {
                this.refresh(cx);
            }
            cx.notify();
        })
        .detach();
        let mut view = Self {
            backend,
            root,
            repo,
            page: Page::Checking,
            configured: false,
            health: Load::Loading,
            candidates: Load::Loading,
            no_policy_at_trunk: false,
            busy: None,
            notice: None,
            error: None,
            editor,
            diagram: Diagram::None,
            diagram_task: None,
            diagram_zoom: DiagramZoom::default(),
            diagram_scroll: ScrollHandle::new(),
            pending_text: None,
            generation: 0,
            scan_seq: 0,
            dismissed: HashSet::new(),
            preview_task: None,
            polling: false,
            scroll: ScrollHandle::new(),
        };
        view.load(cx);
        view
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    /// Show another worktree (the one in front changed), of `repo`.
    pub fn set_root(&mut self, root: String, repo: String, cx: &mut Context<Self>) {
        if root == self.root {
            if !matches!(self.page, Page::Survivor(_)) {
                return;
            }
        } else {
            self.root = root;
            self.repo = repo;
            self.dismissed.clear();
        }
        self.page = Page::Checking;
        self.notice = None;
        self.error = None;
        self.load(cx);
    }

    /// Open the two-minute review of the survivor at `tree`.
    pub fn open_survivor(&mut self, tree: String, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.error = None;
        self.page = Page::Survivor(Box::new(SurvivorPage {
            tree: tree.clone(),
            details: Load::Loading,
            mechanical_open: false,
        }));
        cx.notify();
        let backend = self.backend.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.survivor(Path::new(&tree)) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.generation != generation {
                    return;
                }
                if let Page::Survivor(page) = &mut view.page {
                    page.details = match result {
                        Ok(details) => Load::Ready(Box::new(details)),
                        Err(e) => Load::Failed(e),
                    };
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Find out whether there is a policy, then load what the page needs.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let backend = self.backend.clone();
        let root = PathBuf::from(&self.root);
        cx.spawn(async move |this, cx| {
            let configured =
                cx.background_executor().spawn(async move { backend.configured(&root) }).await;
            let _ = this.update(cx, |view, cx| {
                if view.generation != generation {
                    return;
                }
                view.configured = configured;
                if matches!(view.page, Page::Checking | Page::Dashboard | Page::Uninitialized) {
                    view.page = if configured { Page::Dashboard } else { Page::Uninitialized };
                }
                if configured {
                    view.refresh(cx);
                }
                view.watch_garden(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Check and scan again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let generation = self.generation;
        self.scan_seq += 1;
        let seq = self.scan_seq;
        let root = PathBuf::from(&self.root);
        self.health = Load::Loading;
        self.candidates = Load::Loading;
        cx.notify();
        let backend = self.backend.clone();
        let health_root = root.clone();
        cx.spawn(async move |this, cx| {
            let job = backend.clone();
            let health =
                cx.background_executor().spawn(async move { job.health(&health_root) }).await;
            let _ = this.update(cx, |view, cx| {
                if view.generation == generation && view.scan_seq == seq {
                    view.health = match health {
                        Ok(h) => Load::Ready(h),
                        Err(e) => Load::Failed(e),
                    };
                    cx.notify();
                }
            });
            let candidates =
                cx.background_executor().spawn(async move { backend.candidates(&root) }).await;
            let _ = this.update(cx, |view, cx| {
                if view.generation == generation && view.scan_seq == seq {
                    view.no_policy_at_trunk = matches!(candidates, Ok(None));
                    view.candidates = match candidates {
                        Ok(None) => Load::Ready(Vec::new()),
                        Ok(Some(mut c)) => {
                            c.retain(|c| {
                                !view
                                    .dismissed
                                    .contains(&(c.candidate_id.clone(), c.files_hash.clone()))
                            });
                            Load::Ready(c)
                        }
                        Err(e) => Load::Failed(e),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Refresh what the page shows: the dashboard from whether a policy
    /// exists (it may have gone), a survivor's review from its worktree.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        match &self.page {
            Page::Survivor(page) => {
                let tree = page.tree.clone();
                self.open_survivor(tree, cx);
            }
            Page::Checking | Page::Uninitialized | Page::Dashboard => self.load(cx),
            Page::Proposing { .. } | Page::Proposal(_) => {}
        }
    }

    // --- Bootstrapping ---

    /// Propose a policy in a dry run. Nothing is written.
    pub fn bootstrap(&mut self, refine: bool, cx: &mut Context<Self>) {
        if matches!(self.page, Page::Proposing { .. }) {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        self.page = Page::Proposing { refine };
        self.error = None;
        self.notice = None;
        cx.notify();
        let backend = self.backend.clone();
        let root = PathBuf::from(&self.root);
        let replaces = self.configured;
        cx.spawn(async move |this, cx| {
            let result =
                cx.background_executor().spawn(async move { backend.propose(&root, refine) }).await;
            let _ = this.update(cx, |view, cx| {
                if view.generation != generation {
                    return;
                }
                match result {
                    Ok(proposal) => view.show_proposal(proposal, replaces, cx),
                    Err(e) => {
                        view.error = Some(e);
                        view.page =
                            if view.configured { Page::Dashboard } else { Page::Uninitialized };
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn show_proposal(&mut self, proposal: Proposal, replaces: bool, cx: &mut Context<Self>) {
        let modules = ArchitectureConfig::parse(&proposal.architecture_toml).map(|c| c.modules);
        let text = proposal.architecture_toml.clone();
        let mermaid = proposal.mermaid.clone();
        self.page = Page::Proposal(Box::new(ProposalPage {
            proposal,
            toml: text.clone(),
            modules,
            replaces,
            measured: text.clone(),
            preview_error: None,
        }));
        self.pending_text = Some(text);
        self.render_diagram(mermaid, cx);
        cx.notify();
    }

    fn render_diagram(&mut self, mermaid: Option<String>, cx: &mut Context<Self>) {
        let Some(mermaid) = mermaid else {
            self.diagram = Diagram::None;
            return;
        };
        self.diagram = Diagram::Loading;
        let task = render_mermaid_inline(mermaid, !theme::is_light(), cx);
        self.diagram_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.diagram = match result {
                    Ok(d) => Diagram::Ready { image: d.image, width: d.width, height: d.height },
                    Err(e) => Diagram::Failed(e),
                };
                cx.notify();
            });
        }));
    }

    fn reparse(&mut self, cx: &mut Context<Self>) {
        if self.sync_policy_text(cx) {
            cx.notify();
        }
    }

    /// Take up what the editor holds now, once it holds the proposal.
    /// Answers whether the policy changed.
    fn sync_policy_text(&mut self, cx: &mut Context<Self>) -> bool {
        if self.pending_text.is_some() {
            return false;
        }
        let Page::Proposal(page) = &self.page else { return false };
        let text = self.editor.read(cx).value();
        if text.as_ref() == page.toml {
            return false;
        }
        self.set_policy_text(text.to_string(), cx);
        true
    }

    /// Take `text` as the owner's edit of the proposed policy, and measure
    /// what it would freeze once the editing pauses.
    pub fn set_policy_text(&mut self, text: String, cx: &mut Context<Self>) {
        let Page::Proposal(page) = &mut self.page else { return };
        page.modules = ArchitectureConfig::parse(&text).map(|c| c.modules);
        page.toml = text.clone();
        page.preview_error = None;
        cx.notify();
        if page.modules.is_err() || page.measured == text {
            self.preview_task = None;
            return;
        }
        let backend = self.backend.clone();
        let root = PathBuf::from(&self.root);
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PREVIEW_DELAY).await;
            let toml = text.clone();
            let result =
                cx.background_executor().spawn(async move { backend.measure(&root, &toml) }).await;
            let _ = this.update(cx, |view, cx| {
                let Page::Proposal(page) = &mut view.page else { return };
                if page.toml != text {
                    return;
                }
                match result {
                    Ok(m) => {
                        page.proposal.legacy_edges = m.legacy_edges;
                        page.proposal.legacy_cycles = m.legacy_cycles;
                        page.proposal.mermaid = Some(m.mermaid.clone());
                        page.measured = text;
                        view.render_diagram(Some(m.mermaid), cx);
                    }
                    Err(e) => page.preview_error = Some(e),
                }
                cx.notify();
            });
        }));
    }

    /// Leave a proposal without writing anything.
    pub fn discard_proposal(&mut self, cx: &mut Context<Self>) {
        if matches!(self.page, Page::Proposal(_) | Page::Proposing { .. }) {
            self.generation += 1;
            self.page = if self.configured { Page::Dashboard } else { Page::Uninitialized };
            self.diagram = Diagram::None;
            self.diagram_task = None;
            if self.configured {
                self.refresh(cx);
            }
            cx.notify();
        }
    }

    /// Write the edited policy and freeze the ratchet.
    pub fn confirm_proposal(&mut self, cx: &mut Context<Self>) {
        self.sync_policy_text(cx);
        let Page::Proposal(page) = &self.page else { return };
        if self.busy.is_some() || page.modules.is_err() || page.measured != page.toml {
            return;
        }
        let toml = page.toml.clone();
        let state = page.proposal.state.clone();
        self.busy = Some(Busy::Confirming);
        self.error = None;
        cx.notify();
        let backend = self.backend.clone();
        let root = PathBuf::from(&self.root);
        cx.spawn(async move |this, cx| {
            let result =
                cx.background_executor().spawn(async move { backend.confirm(&root, &toml, &state) }).await;
            let _ = this.update(cx, |view, cx| {
                view.busy = None;
                match result {
                    Ok((edges, cycles)) => {
                        view.configured = true;
                        view.notice = Some(format!(
                            "Policy written and ratchet frozen: {edges} legacy edges and {cycles} cycles recorded. Commit .tempest/ so the Gardener sees them at trunk."
                        ));
                        view.page = Page::Dashboard;
                        view.diagram = Diagram::None;
                        view.refresh(cx);
                    }
                    Err(e) => view.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // --- The dashboard's actions ---

    pub fn tighten(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(Busy::Tightening);
        cx.notify();
        let backend = self.backend.clone();
        let root = PathBuf::from(&self.root);
        cx.spawn(async move |this, cx| {
            let result =
                cx.background_executor().spawn(async move { backend.tighten(&root) }).await;
            let _ = this.update(cx, |view, cx| {
                view.busy = None;
                match result {
                    Ok((edges, cycles)) => {
                        view.notice = Some(format!(
                            "Ratchet tightened: {edges} legacy edges and {cycles} cycles remain."
                        ));
                        view.refresh(cx);
                    }
                    Err(e) => view.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn dismiss_candidate(&mut self, candidate_id: &str, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Load::Ready(list) = &self.candidates else { return };
        let Some(candidate) = list.iter().find(|c| c.candidate_id == candidate_id).cloned() else {
            return;
        };
        self.busy = Some(Busy::Dismissing(candidate.candidate_id.clone()));
        cx.notify();
        let backend = self.backend.clone();
        let root = PathBuf::from(&self.root);
        cx.spawn(async move |this, cx| {
            let c = candidate.clone();
            let result = cx
                .background_executor()
                .spawn(async move { backend.dismiss_candidate(&root, &c) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.busy = None;
                match result {
                    Ok(()) => {
                        // Its content: changed files make it a candidate again.
                        view.dismissed
                            .insert((candidate.candidate_id.clone(), candidate.files_hash.clone()));
                        if let Load::Ready(list) = &mut view.candidates {
                            list.retain(|c| c.candidate_id != candidate.candidate_id);
                        }
                        view.notice = Some(format!("Dismissed {}.", candidate.subject));
                    }
                    Err(e) => view.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Gardening slots free: the Gardener skips candidates when none is.
    fn free_slots(&self) -> Option<usize> {
        match &self.health {
            Load::Ready(h) => Some(h.max_open_worktrees.saturating_sub(h.open_worktrees)),
            _ => None,
        }
    }

    /// How many candidates a sweep takes: one per free slot.
    fn sweep_size(&self) -> usize {
        self.free_slots().unwrap_or(1).max(1)
    }

    /// Run the Gardener over the top of the queue, or over one candidate.
    pub fn run_gardener(&mut self, only: Option<String>, cx: &mut Context<Self>) {
        // A single candidate is run as the row shows it: its id and content.
        let only = match only {
            Some(id) => {
                let Load::Ready(list) = &self.candidates else { return };
                let Some(c) = list.iter().find(|c| c.candidate_id == id) else { return };
                Some((c.candidate_id.clone(), c.files_hash.clone()))
            }
            None => None,
        };
        let root = self.root.clone();
        let key = self.repo.clone();
        {
            let mut runs = GARDEN_RUNS.lock();
            if runs.get(&key).is_some_and(|r| r.finished.is_none()) {
                return;
            }
            runs.insert(key.clone(), GardenRun { stage: GardenStage::Scanning, finished: None });
        }
        let max = if only.is_some() { 1 } else { self.sweep_size() };
        signal_garden(cx);
        self.notice = None;
        self.error = None;
        let backend = self.backend.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .spawn(async move {
                    let progress = |stage: GardenStage| {
                        if let Some(run) = GARDEN_RUNS.lock().get_mut(&key) {
                            run.stage = stage;
                        }
                    };
                    // A run that panics must still end, or no other could start.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let only = only.as_ref().map(|(id, hash)| (id.as_str(), hash.as_str()));
                        backend.garden(Path::new(&root), only, max, &progress)
                    }))
                    .unwrap_or_else(|_| Err("The Gardener crashed.".to_owned()))
                    .map(|reports| reports.iter().map(garden_outcome).collect::<Vec<_>>());
                    if let Some(run) = GARDEN_RUNS.lock().get_mut(&key) {
                        run.finished = Some(result);
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| view.collect_garden(cx));
            // Every other screen hears of the end, even with this one closed.
            cx.update(signal_garden);
        })
        .detach();
        self.watch_garden(cx);
        cx.notify();
    }

    /// Whether a garden run for this repository is going.
    pub fn gardening(&self) -> bool {
        garden_run(&self.repo).is_some_and(|r| r.finished.is_none())
    }

    /// While a run goes, repaint its progress; pick up its end.
    fn watch_garden(&mut self, cx: &mut Context<Self>) {
        self.collect_garden(cx);
        if self.polling || !self.gardening() {
            return;
        }
        self.polling = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_RUNNING).await;
                let going = this.update(cx, |view, cx| {
                    view.collect_garden(cx);
                    cx.notify();
                    let going = view.gardening();
                    view.polling = going;
                    going
                });
                if !matches!(going, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Report a finished run once, and show what it changed.
    fn collect_garden(&mut self, cx: &mut Context<Self>) {
        let finished = {
            let mut runs = GARDEN_RUNS.lock();
            if runs.get(&self.repo).is_some_and(|r| r.finished.is_some()) {
                runs.remove(&self.repo).and_then(|r| r.finished)
            } else {
                None
            }
        };
        let Some(result) = finished else { return };
        match result {
            Ok(lines) if lines.is_empty() => {
                self.notice = Some("The Gardener found nothing to do at trunk.".into());
            }
            Ok(lines) => self.notice = Some(lines.join("\n")),
            Err(e) => self.error = Some(format!("The Gardener stopped: {e}")),
        }
        if self.configured && matches!(self.page, Page::Dashboard) {
            self.refresh(cx);
        }
        cx.emit(ArchitectureViewEvent::WorktreesChanged);
        cx.notify();
    }

    // --- The survivor's actions ---

    /// Apply (`true`) or dismiss the survivor on screen.
    pub fn finish_survivor(&mut self, apply: bool, cx: &mut Context<Self>) {
        let Page::Survivor(page) = &self.page else { return };
        if self.busy.is_some() || !matches!(page.details, Load::Ready(_)) {
            return;
        }
        // An edited survivor is not what passed. `finish_survivor` refuses
        // both, so its owner's edits are never lost with the worktree.
        if matches!(&page.details, Load::Ready(d) if d.edited) {
            return;
        }
        let tree = page.tree.clone();
        self.busy = Some(if apply { Busy::Applying } else { Busy::DismissingSurvivor });
        self.error = None;
        cx.notify();
        let backend = self.backend.clone();
        // Hold the screen until the job ends, so its outcome (and the removed
        // worktree) still reaches the app if the owner closes it meanwhile.
        let this = cx.entity();
        cx.spawn(async move |_, cx| {
            let job = tree.clone();
            let result = cx
                .background_executor()
                .spawn(async move { backend.finish(Path::new(&job), apply) })
                .await;
            this.update(cx, |view, cx| {
                view.busy = None;
                match &result {
                    Ok(message) => {
                        view.notice = Some(message.clone());
                        view.back_to_dashboard(cx);
                    }
                    Err(e) => view.error = Some(e.clone()),
                }
                cx.emit(ArchitectureViewEvent::SurvivorFinished { tree, outcome: result });
                cx.notify();
            });
        })
        .detach();
    }

    pub fn back_to_dashboard(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.page = if self.configured { Page::Dashboard } else { Page::Checking };
        self.load(cx);
    }

    // --- For tests and the app ---

    pub fn page_name(&self) -> &'static str {
        match self.page {
            Page::Checking => "checking",
            Page::Uninitialized => "uninitialized",
            Page::Proposing { .. } => "proposing",
            Page::Proposal(_) => "proposal",
            Page::Dashboard => "dashboard",
            Page::Survivor(_) => "survivor",
        }
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn survivor_tree(&self) -> Option<&str> {
        match &self.page {
            Page::Survivor(page) => Some(&page.tree),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Rendering.
// ---------------------------------------------------------------------------

impl ArchitectureView {
    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut left = div()
            .flex()
            .items_center()
            .gap_2()
            .child(Icon::new(IconName::Network).with_size(px(16.)).text_color(theme::teal()))
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Architecture"),
            )
            .child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(theme::surface0())
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(short_name(&self.root)),
            );
        if self.gardening() {
            left = left.child(pill("Gardening", theme::green()));
        }
        let mut right = div().flex().items_center().gap_2();
        if matches!(self.page, Page::Dashboard) {
            right = right.child(
                Button::new("arch-rescan")
                    .debug_selector(|| "arch-rescan".to_owned())
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .label("Re-scan")
                    // Load again: the policy itself may have gone.
                    .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
            );
        }
        right = right.child(
            Button::new("arch-close")
                .debug_selector(|| "arch-close".to_owned())
                .ghost()
                .small()
                .icon(IconName::X)
                .tooltip("Close")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(ArchitectureViewEvent::Close))),
        );
        div()
            .h(px(44.))
            .flex_none()
            .px_4()
            .flex()
            .items_center()
            .justify_between()
            .bg(theme::mantle())
            .border_b_1()
            .border_color(theme::surface0())
            .child(left)
            .child(right)
            .into_any_element()
    }

    fn render_messages(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.notice.is_none() && self.error.is_none() {
            return None;
        }
        let mut col = div().flex().flex_col().gap_2();
        if let Some(error) = &self.error {
            col = col.child(
                div()
                    .id("arch-error")
                    .debug_selector(|| "arch-error".to_owned())
                    .p_2()
                    .rounded_md()
                    .bg(theme::red().opacity(0.12))
                    .border_l_2()
                    .border_color(theme::red())
                    .flex()
                    .items_start()
                    .gap_2()
                    .text_size(px(12.))
                    .child(Icon::new(IconName::CircleX).with_size(px(14.)).text_color(theme::red()))
                    .child(div().flex_1().child(error.clone()))
                    .child(
                        Button::new("arch-error-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.error = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(notice) = &self.notice {
            col = col.child(
                div()
                    .id("arch-notice")
                    .debug_selector(|| "arch-notice".to_owned())
                    .p_2()
                    .rounded_md()
                    .bg(theme::blue().opacity(0.10))
                    .border_l_2()
                    .border_color(theme::blue())
                    .flex()
                    .items_start()
                    .gap_2()
                    .text_size(px(12.))
                    .child(Icon::new(IconName::Info).with_size(px(14.)).text_color(theme::blue()))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .children(notice.lines().map(|line| div().child(line.to_owned()))),
                    )
                    .child(
                        Button::new("arch-notice-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.notice = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        Some(col.into_any_element())
    }

    fn render_centered(&self, body: impl IntoElement) -> AnyElement {
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .child(div().max_w(px(560.)).w_full().child(body))
            .into_any_element()
    }

    fn render_uninitialized(&self, cx: &mut Context<Self>) -> AnyElement {
        let body = card()
            .p_5()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::Network).with_size(px(18.)).text_color(theme::teal()),
                    )
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("No architecture policy yet"),
                    ),
            )
            .child(div().text_size(px(12.)).text_color(theme::subtext()).child(
                "Tempest can propose modules from the import graph, directory layout and the \
                 last 180 days of history, with the allowed dependency directions kept acyclic. \
                 You review and edit the proposal before anything is written.",
            ))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("arch-bootstrap")
                            .debug_selector(|| "arch-bootstrap".to_owned())
                            .primary()
                            .small()
                            .icon(IconName::Sparkles)
                            .label("Bootstrap Architecture")
                            .tooltip("Refine names and directions with Claude or Codex")
                            .on_click(cx.listener(|this, _, _, cx| this.bootstrap(true, cx))),
                    )
                    .child(
                        Button::new("arch-bootstrap-deterministic")
                            .debug_selector(|| "arch-bootstrap-deterministic".to_owned())
                            .outline()
                            .small()
                            .label("Deterministic Only")
                            .on_click(cx.listener(|this, _, _, cx| this.bootstrap(false, cx))),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child("Nothing is written until you press Confirm & Freeze Ratchet."),
            );
        self.render_centered(body)
    }

    fn render_proposing(&self, refine: bool) -> AnyElement {
        let text = if refine {
            "Proposing modules and asking an agent to refine them…"
        } else {
            "Proposing modules from imports and history…"
        };
        self.render_centered(
            card().p_5().child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(13.))
                    .child(
                        Icon::new(IconName::LoaderCircle)
                            .with_size(px(14.))
                            .text_color(theme::blue()),
                    )
                    .child(text),
            ),
        )
    }

    fn render_proposal(&self, page: &ProposalPage, cx: &mut Context<Self>) -> AnyElement {
        let p = &page.proposal;
        let module_count = page.modules.as_ref().map(Vec::len).unwrap_or(0);
        let valid = page.modules.is_ok();
        let measured = page.measured == page.toml;
        let confirming = self.busy == Some(Busy::Confirming);
        let toolbar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .child(pill(format!("{module_count} modules"), theme::teal()))
                    .child(pill(format!("{} files", p.files), theme::overlay()))
                    .child(pill(format!("{} legacy edges", p.legacy_edges), theme::yellow()))
                    .child(pill(format!("{} legacy cycles", p.legacy_cycles), theme::yellow()))
                    .when(valid && !measured && page.preview_error.is_none(), |row| {
                        row.child(
                            div()
                                .debug_selector(|| "arch-proposal-measuring".to_owned())
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child("Updating the preview for your edits…"),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::overlay())
                            .child(format!("Proposed by: {}", p.refinement)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("arch-proposal-discard")
                            .debug_selector(|| "arch-proposal-discard".to_owned())
                            .ghost()
                            .small()
                            .label("Discard")
                            .disabled(confirming)
                            .on_click(cx.listener(|this, _, _, cx| this.discard_proposal(cx))),
                    )
                    .child(
                        Button::new("arch-proposal-confirm")
                            .debug_selector(|| "arch-proposal-confirm".to_owned())
                            .primary()
                            .small()
                            .icon(IconName::Check)
                            .label("Confirm & Freeze Ratchet")
                            .loading(confirming)
                            .disabled(!valid || !measured || confirming)
                            .on_click(cx.listener(|this, _, _, cx| this.confirm_proposal(cx))),
                    ),
            );

        let mut left = div().flex_1().min_w_0().flex().flex_col().gap_3();
        if page.replaces {
            left = left.child(
                div()
                    .p_2()
                    .rounded_md()
                    .bg(theme::yellow().opacity(0.10))
                    .border_l_2()
                    .border_color(theme::yellow())
                    .text_size(px(12.))
                    .child(
                        "Confirming replaces .tempest/architecture.toml and freezes today's debt \
                         in .tempest/ratchet.json.",
                    ),
            );
        }
        if let Some(e) = &page.preview_error {
            left = left.child(
                div()
                    .debug_selector(|| "arch-proposal-preview-error".to_owned())
                    .text_size(px(12.))
                    .text_color(theme::red())
                    .child(format!("Could not measure the edited policy: {e}")),
            );
        }
        left = left.child(self.render_diagram_header(cx)).child(self.render_diagram_box());
        left = left.child(section_title("MODULES"));
        match &page.modules {
            Ok(modules) => {
                for (i, m) in modules.iter().enumerate() {
                    left = left.child(Self::render_module(i, m));
                }
            }
            Err(e) => {
                left = left.child(
                    div()
                        .id("arch-proposal-invalid")
                        .debug_selector(|| "arch-proposal-invalid".to_owned())
                        .text_size(px(12.))
                        .text_color(theme::red())
                        .child(e.clone()),
                )
            }
        }
        let right = div()
            .w(px(420.))
            .flex_none()
            .flex()
            .flex_col()
            .gap_2()
            .child(section_title(".tempest/architecture.toml"))
            .child(
                div()
                    .rounded_md()
                    .border_1()
                    .border_color(if valid { theme::surface0() } else { theme::red() })
                    .bg(theme::crust())
                    .font_family(theme::mono_font())
                    .text_size(px(12.))
                    .child(Textarea::new(&self.editor).appearance(false).h(px(520.))),
            );
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(toolbar)
            .child(div().flex().gap_4().items_start().child(left).child(right))
            .into_any_element()
    }

    /// The dependency graph's heading and its zoom and pop-out controls.
    fn render_diagram_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(section_title("DEPENDENCY GRAPH"))
            .child(div().flex_1());
        if matches!(self.diagram, Diagram::Ready { .. }) {
            let fitted = self.fitted_scale();
            let next_out = self.diagram_zoom.step_out_from(fitted);
            let next_in = self.diagram_zoom.step_in_from(fitted);
            let is_fit = self.diagram_zoom == DiagramZoom::Fit;
            row = row
                .child(
                    Button::new("arch-diagram-zoom-out")
                        .debug_selector(|| "arch-diagram-zoom-out".to_owned())
                        .ghost()
                        .xsmall()
                        .icon(IconName::ZoomOut)
                        .tooltip("Zoom out")
                        .disabled(next_out.is_none())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(zoom) = next_out {
                                this.set_diagram_zoom(zoom, cx);
                            }
                        })),
                )
                .child(
                    Button::new("arch-diagram-zoom-reset")
                        .debug_selector(|| "arch-diagram-zoom-reset".to_owned())
                        .ghost()
                        .xsmall()
                        .label(self.diagram_zoom.label())
                        .tooltip("Show at 100%")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_diagram_zoom(DiagramZoom::Scale(1.), cx)
                        })),
                )
                .child(
                    Button::new("arch-diagram-zoom-in")
                        .debug_selector(|| "arch-diagram-zoom-in".to_owned())
                        .ghost()
                        .xsmall()
                        .icon(IconName::ZoomIn)
                        .tooltip("Zoom in")
                        .disabled(next_in.is_none())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(zoom) = next_in {
                                this.set_diagram_zoom(zoom, cx);
                            }
                        })),
                )
                .child(
                    Button::new("arch-diagram-zoom-fit")
                        .debug_selector(|| "arch-diagram-zoom-fit".to_owned())
                        .ghost()
                        .xsmall()
                        .label("Fit")
                        .selected(is_fit)
                        .tooltip(if is_fit { "Show at 100%" } else { "Fit the graph in the box" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let next =
                                if is_fit { DiagramZoom::Scale(1.) } else { DiagramZoom::Fit };
                            this.set_diagram_zoom(next, cx)
                        })),
                );
        }
        if self.diagram_source().is_some() {
            row = row.child(
                Button::new("arch-diagram-pop-out")
                    .debug_selector(|| "arch-diagram-pop-out".to_owned())
                    .ghost()
                    .xsmall()
                    .icon(IconName::ExternalLink)
                    .label("Pop Out")
                    .tooltip("Open the graph in a window of its own")
                    .on_click(cx.listener(|this, _, _, cx| this.pop_out_diagram(cx))),
            );
        }
        row.into_any_element()
    }

    /// The scale Fit shows the graph at, once the box has been laid out.
    fn fitted_scale(&self) -> Option<f32> {
        let Diagram::Ready { width, height, .. } = &self.diagram else { return None };
        if self.diagram_zoom != DiagramZoom::Fit {
            return None;
        }
        // Fit's box has a fixed height. Only its width is taken from the last
        // layout: that is the same in every mode, where the height is not.
        let bw = f32::from(self.diagram_scroll.bounds().size.width);
        (bw > 1. && *width > 0. && *height > 0.).then(|| {
            let avail_w = (bw - DIAGRAM_PADDING).max(1.);
            (avail_w / width).min(DIAGRAM_MAX_H / height).min(1.)
        })
    }

    pub fn diagram_zoom(&self) -> DiagramZoom {
        self.diagram_zoom
    }

    pub fn set_diagram_zoom(&mut self, zoom: DiagramZoom, cx: &mut Context<Self>) {
        let zoom = match zoom {
            DiagramZoom::Scale(s) if s.is_nan() => return,
            DiagramZoom::Scale(s) => {
                DiagramZoom::Scale(s.clamp(DiagramZoom::MIN_SCALE, DiagramZoom::MAX_SCALE))
            }
            DiagramZoom::Fit => DiagramZoom::Fit,
        };
        if zoom != self.diagram_zoom {
            self.diagram_zoom = zoom;
            cx.notify();
        }
    }

    /// The Mermaid source of the graph the proposal shows.
    fn diagram_source(&self) -> Option<&str> {
        match &self.page {
            Page::Proposal(page) => page.proposal.mermaid.as_deref(),
            _ => None,
        }
    }

    /// Ask for the dependency graph in a window of its own.
    pub fn pop_out_diagram(&mut self, cx: &mut Context<Self>) {
        let Some(mermaid) = self.diagram_source() else { return };
        let mermaid = mermaid.to_owned();
        let title = format!("{} dependency graph", short_name(&self.root));
        cx.emit(ArchitectureViewEvent::PopOutDiagram { title, mermaid });
    }

    fn render_diagram_box(&self) -> AnyElement {
        let frame = div()
            .id("arch-diagram")
            .debug_selector(|| "arch-diagram".to_owned())
            .rounded_md()
            .border_1()
            .border_color(theme::surface0())
            .bg(theme::crust())
            .text_size(px(11.))
            .text_color(theme::overlay());
        let Diagram::Ready { image, width, height } = &self.diagram else {
            let frame = frame.p_2();
            return match &self.diagram {
                Diagram::Loading => frame.child("Drawing the module graph…"),
                Diagram::Failed(e) => frame.child(format!("Could not draw it: {e}")),
                _ => frame.child("No diagram."),
            }
            .into_any_element();
        };
        let (width, height) = (width.max(1.), height.max(1.));
        match self.diagram_zoom {
            DiagramZoom::Fit => frame
                .h(px(DIAGRAM_MAX_H + DIAGRAM_PADDING))
                .p_3()
                .overflow_hidden()
                .track_scroll(&self.diagram_scroll)
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("arch-diagram-canvas")
                        .debug_selector(|| "arch-diagram-canvas".to_owned())
                        .size_full()
                        .max_w(px(width))
                        .child(img(image.clone()).object_fit(ObjectFit::Contain).size_full()),
                )
                .into_any_element(),
            DiagramZoom::Scale(scale) => {
                let (w, h) = (width * scale, height * scale);
                let viewport_h = h.clamp(DIAGRAM_MIN_H, DIAGRAM_MAX_H);
                frame
                    .h(px(viewport_h + DIAGRAM_PADDING))
                    // With nothing to scroll vertically, a mouse wheel pans
                    // sideways, which GPUI does for a horizontal box only.
                    .map(|el| {
                        if h > viewport_h {
                            el.overflow_scroll()
                        } else {
                            el.overflow_x_scroll().overflow_y_hidden()
                        }
                    })
                    .track_scroll(&self.diagram_scroll)
                    .child(
                        div()
                            .w(px(w + DIAGRAM_PADDING))
                            .min_w_full()
                            .h(px(h + DIAGRAM_PADDING))
                            .min_h_full()
                            .p_3()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .id("arch-diagram-canvas")
                                    .debug_selector(|| "arch-diagram-canvas".to_owned())
                                    .flex_none()
                                    .w(px(w))
                                    .h(px(h))
                                    .child(img(image.clone()).w(px(w)).h(px(h))),
                            ),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_module(index: usize, m: &ModuleSpec) -> AnyElement {
        let row = |label: &'static str, values: &[String]| {
            div()
                .flex()
                .gap_2()
                .text_size(px(11.))
                .child(div().w(px(84.)).flex_none().text_color(theme::overlay()).child(label))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(theme::mono_font())
                        .text_color(theme::subtext())
                        .child(if values.is_empty() {
                            "—".to_owned()
                        } else {
                            values.join(", ")
                        }),
                )
        };
        let mut c = card()
            .id(SharedString::from(format!("arch-module-{index}")))
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(m.name.clone()),
                    )
                    .when(!m.allow_deps.is_empty(), |d| {
                        d.child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::teal())
                                .child(format!("→ {}", m.allow_deps.join(", "))),
                        )
                    }),
            )
            .child(row("Paths", &m.paths))
            .child(row("Entrypoints", &m.entrypoints));
        if !m.remediation.trim().is_empty() {
            c = c.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(format!("Remediation: {}", m.remediation.trim())),
            );
        }
        c.into_any_element()
    }

    fn render_health(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut c = card().id("arch-health").debug_selector(|| "arch-health".to_owned());
        let h = match &self.health {
            Load::Loading => {
                return c
                    .child(section_title("HEALTH & RATCHET"))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child("Checking boundaries…"),
                    )
                    .into_any_element();
            }
            Load::Failed(e) => {
                return c
                    .child(section_title("HEALTH & RATCHET"))
                    .child(div().text_size(px(12.)).text_color(theme::red()).child(e.clone()))
                    .into_any_element();
            }
            Load::Ready(h) => h,
        };
        let (status, color, icon) = if h.violations.is_empty() {
            ("Boundaries hold".to_owned(), theme::green(), IconName::CircleCheck)
        } else {
            (
                format!(
                    "{} new violation{}",
                    h.violations.len(),
                    if h.violations.len() == 1 { "" } else { "s" }
                ),
                theme::red(),
                IconName::TriangleAlert,
            )
        };
        let tightening = self.busy == Some(Busy::Tightening);
        let mut actions = div().flex().items_center().gap_2();
        if h.can_tighten {
            actions = actions.child(
                Button::new("arch-tighten")
                    .debug_selector(|| "arch-tighten".to_owned())
                    .outline()
                    .small()
                    .icon(IconName::Check)
                    .label("Tighten Ratchet")
                    .tooltip("Drop allowances for debt that is gone")
                    .loading(tightening)
                    .disabled(self.busy.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.tighten(cx))),
            );
        }
        actions = actions.child(
            Button::new("arch-repropose")
                .debug_selector(|| "arch-repropose".to_owned())
                .ghost()
                .small()
                .label("Propose Again")
                .tooltip("Propose a new policy in a dry run; nothing is written until you confirm")
                .disabled(self.busy.is_some())
                .on_click(cx.listener(|this, _, _, cx| this.bootstrap(false, cx))),
        );
        c = c.child(section_title("HEALTH & RATCHET")).child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .text_size(px(13.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(Icon::new(icon).with_size(px(14.)))
                                .child(status),
                        )
                        .child(Self::counter("Legacy edges", h.legacy_edges))
                        .child(Self::counter("Legacy cycles", h.legacy_cycles))
                        .child(div().text_size(px(12.)).text_color(theme::subtext()).child(
                            format!("Gardening {}/{}", h.open_worktrees, h.max_open_worktrees),
                        )),
                )
                .child(actions),
        );
        for (i, v) in h.violations.iter().enumerate() {
            let worktree = self.root.clone();
            let path = v.file.clone();
            let line = (v.line > 0).then_some(v.line as u32);
            let place = if v.line > 0 { format!("{}:{}", v.file, v.line) } else { v.file.clone() };
            c = c.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme::surface0())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(pill(v.kind, theme::red()))
                            .child(
                                div()
                                    .id(SharedString::from(format!("arch-violation-{i}")))
                                    .debug_selector(move || format!("arch-violation-{i}"))
                                    .cursor_pointer()
                                    .text_size(px(11.))
                                    .font_family(theme::mono_font())
                                    .text_color(theme::link())
                                    .hover(|s| s.underline())
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(ArchitectureViewEvent::OpenFile {
                                            worktree: worktree.clone(),
                                            path: path.clone(),
                                            line,
                                        });
                                    }))
                                    .child(place),
                            ),
                    )
                    .child(div().text_size(px(12.)).child(v.summary.clone()))
                    .when(!v.remediation.trim().is_empty(), |d| {
                        d.child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::subtext())
                                .child(format!("Remediation: {}", v.remediation.trim())),
                        )
                    }),
            );
        }
        c.into_any_element()
    }

    fn counter(label: &'static str, value: usize) -> AnyElement {
        div()
            .flex()
            .items_center()
            .gap_1()
            .text_size(px(12.))
            .child(div().text_color(theme::subtext()).child(label))
            .child(
                div()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child(value.to_string()),
            )
            .into_any_element()
    }

    fn render_garden_progress(&self) -> Option<AnyElement> {
        let run = garden_run(&self.repo).filter(|r| r.finished.is_none())?;
        let current = stage_index(&run.stage);
        let mut steps = div().flex().items_center().gap_1();
        for (i, name) in STAGES.iter().enumerate() {
            let color = match current.map(|c| i.cmp(&c)) {
                Some(std::cmp::Ordering::Less) => theme::green(),
                Some(std::cmp::Ordering::Equal) => theme::blue(),
                _ => theme::overlay(),
            };
            if i > 0 {
                steps = steps.child(
                    Icon::new(IconName::ChevronRight)
                        .with_size(px(11.))
                        .text_color(theme::overlay()),
                );
            }
            steps = steps.child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .when(current == Some(i), |d| d.bg(theme::blue().opacity(0.16)))
                    .text_size(px(11.))
                    .text_color(color)
                    .child(*name),
            );
        }
        Some(
            card()
                .id("arch-garden-progress")
                .debug_selector(|| "arch-garden-progress".to_owned())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Sprout)
                                .with_size(px(14.))
                                .text_color(theme::green()),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child("The Gardener is working"),
                        )
                        .children(stage_subject(&run.stage).map(|s| {
                            let text = match &run.stage {
                                GardenStage::Finished { status, .. } => {
                                    format!("{s} ended ({status}); going on")
                                }
                                _ => s.to_owned(),
                            };
                            div()
                                .text_size(px(11.))
                                .text_color(theme::subtext())
                                .truncate()
                                .child(text)
                        })),
                )
                .child(steps)
                .child(div().text_size(px(11.)).text_color(theme::overlay()).child(
                    "Runs in the background: you can close this screen. Survivors appear \
                         under Gardening in the sidebar.",
                ))
                .into_any_element(),
        )
    }

    fn render_survivors(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Load::Ready(h) = &self.health else { return None };
        if h.survivors.is_empty() {
            return None;
        }
        let mut c =
            card().child(section_title(format!("WAITING FOR REVIEW  {}", h.survivors.len())));
        for (i, s) in h.survivors.iter().enumerate() {
            let tree = s.worktree.to_string_lossy().into_owned();
            let (label, color) = signal_label(s.signal);
            c = c.child(
                div()
                    .id(SharedString::from(format!("arch-survivor-{i}")))
                    .debug_selector(move || format!("arch-survivor-{i}"))
                    .p_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|st| st.bg(theme::surface0()))
                    .flex()
                    .items_center()
                    .gap_2()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_survivor(tree.clone(), cx);
                    }))
                    .child(
                        Icon::new(IconName::Sprout).with_size(px(14.)).text_color(theme::green()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().text_size(px(13.)).truncate().child(s.title.clone()))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::overlay())
                                    .truncate()
                                    .child(s.subject.clone()),
                            ),
                    )
                    .child(pill(label, color))
                    .child(div().text_size(px(11.)).text_color(theme::blue()).child("Review")),
            );
        }
        Some(c.into_any_element())
    }

    fn render_candidates(&self, cx: &mut Context<Self>) -> AnyElement {
        let gardening = self.gardening();
        let sweep = self.sweep_size();
        let full = self.free_slots() == Some(0);
        let can_run = !gardening && self.busy.is_none() && !full;
        let run_tip = if full {
            "Every gardening slot is taken: apply or dismiss a survivor first"
        } else {
            "Triage, build, gate and review the top candidates in worktrees"
        };
        let mut c = card().id("arch-candidates").debug_selector(|| "arch-candidates".to_owned());
        c = c.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(section_title("HOTSPOT CANDIDATES"))
                .child(
                    Button::new("arch-run-gardener")
                        .debug_selector(|| "arch-run-gardener".to_owned())
                        .primary()
                        .small()
                        .icon(IconName::Sprout)
                        .label(format!("Run Gardener (top {sweep})"))
                        .tooltip(run_tip)
                        .disabled(
                            !can_run
                                || !matches!(&self.candidates, Load::Ready(l) if !l.is_empty()),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.run_gardener(None, cx))),
                ),
        );
        let list = match &self.candidates {
            Load::Loading => {
                return c
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::overlay())
                            .child("Scanning for dead code, ratchet edges and shared contracts…"),
                    )
                    .into_any_element();
            }
            Load::Failed(e) => {
                return c
                    .child(div().text_size(px(12.)).text_color(theme::red()).child(e.clone()))
                    .into_any_element();
            }
            Load::Ready(list) => list,
        };
        if list.is_empty() {
            let why = if self.no_policy_at_trunk {
                "The Gardener works from trunk, which has no policy yet. \
                 Commit .tempest/ and merge it to trunk to see candidates here. \
                 If it is already merged, run git fetch, then Re-scan."
            } else {
                "Nothing to garden: no candidates outside cooldown."
            };
            return c
                .child(
                    div()
                        .debug_selector(|| "arch-candidates-empty".to_owned())
                        .text_size(px(12.))
                        .text_color(theme::overlay())
                        .child(why),
                )
                .into_any_element();
        }
        for (i, cand) in list.iter().enumerate() {
            let (label, color) = signal_label(cand.signal_kind);
            let id = cand.candidate_id.clone();
            let dismiss_id = cand.candidate_id.clone();
            let dismissing = self.busy == Some(Busy::Dismissing(cand.candidate_id.clone()));
            let files = if cand.files.len() > 3 {
                format!("{} and {} more", cand.files[..3].join(", "), cand.files.len() - 3)
            } else {
                cand.files.join(", ")
            };
            c = c.child(
                div()
                    .id(SharedString::from(format!("arch-candidate-{i}")))
                    .debug_selector(move || format!("arch-candidate-{i}"))
                    .pt_2()
                    .border_t_1()
                    .border_color(theme::surface0())
                    .flex()
                    .items_start()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(pill(label, color))
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .truncate()
                                            .child(cand.subject.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::subtext())
                                    .child(cand.evidence.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_3()
                                    .text_size(px(11.))
                                    .text_color(theme::overlay())
                                    .child(self.churn(cand.recent_commits))
                                    .child(format!("fan-out {}", cand.caller_fanout))
                                    .child(format!("score {:.2}", cand.score)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_family(theme::mono_font())
                                    .text_color(theme::overlay())
                                    .truncate()
                                    .child(files),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!("arch-candidate-run-{i}")))
                                    .debug_selector(move || format!("arch-candidate-run-{i}"))
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::Play)
                                    .label("Run Gardener")
                                    .disabled(!can_run)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_gardener(Some(id.clone()), cx);
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "arch-candidate-dismiss-{i}"
                                )))
                                .debug_selector(move || format!("arch-candidate-dismiss-{i}"))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Clock)
                                .label("Dismiss")
                                .tooltip("Cool this candidate down so it does not come back")
                                .loading(dismissing)
                                .disabled(self.busy.is_some())
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.dismiss_candidate(&dismiss_id, cx);
                                    },
                                )),
                            ),
                    ),
            );
        }
        c.into_any_element()
    }

    fn render_dashboard(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(self.render_health(cx))
            .children(self.render_garden_progress())
            .children(self.render_survivors(cx))
            .child(self.render_candidates(cx))
            .into_any_element()
    }

    // --- The two-minute review ---

    fn render_survivor(&self, page: &SurvivorPage, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy.is_some();
        let ready = matches!(page.details, Load::Ready(_));
        // Gates passed a tree this one no longer is: both would be refused.
        let edited = matches!(&page.details, Load::Ready(d) if d.edited);
        let tree = page.tree.clone();
        let bar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                Button::new("arch-survivor-back")
                    .debug_selector(|| "arch-survivor-back".to_owned())
                    .ghost()
                    .small()
                    .icon(IconName::ArrowLeft)
                    .label("Architecture")
                    .on_click(cx.listener(|this, _, _, cx| this.back_to_dashboard(cx))),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("arch-survivor-open")
                            .debug_selector(|| "arch-survivor-open".to_owned())
                            .outline()
                            .small()
                            .icon(IconName::ExternalLink)
                            .label("Open Worktree")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(ArchitectureViewEvent::OpenWorktree(tree.clone()));
                            })),
                    )
                    .child(
                        Button::new("arch-survivor-dismiss")
                            .debug_selector(|| "arch-survivor-dismiss".to_owned())
                            .danger()
                            .small()
                            .icon(IconName::X)
                            .label("Dismiss")
                            .tooltip("Remove the worktree and keep this candidate from coming back")
                            .loading(self.busy == Some(Busy::DismissingSurvivor))
                            .disabled(busy || !ready || edited)
                            .on_click(cx.listener(|this, _, _, cx| this.finish_survivor(false, cx))),
                    )
                    .child(
                        Button::new("arch-survivor-apply")
                            .debug_selector(|| "arch-survivor-apply".to_owned())
                            .primary()
                            .small()
                            .icon(IconName::Check)
                            .label("Apply")
                            .tooltip("Commit the reviewed tree and its tightened ratchet, fast-forward the primary checkout, and remove the worktree")
                            .loading(self.busy == Some(Busy::Applying))
                            .disabled(busy || !ready || edited)
                            .on_click(cx.listener(|this, _, _, cx| this.finish_survivor(true, cx))),
                    ),
            );
        let body = match &page.details {
            Load::Loading => div()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child("Reading the survivor and classifying its changes against a clean base…")
                .into_any_element(),
            Load::Failed(e) => div()
                .text_size(px(12.))
                .text_color(theme::red())
                .child(e.clone())
                .into_any_element(),
            Load::Ready(d) => self.render_survivor_details(d, page.mechanical_open, cx),
        };
        div().flex().flex_col().gap_3().child(bar).child(body).into_any_element()
    }

    fn render_survivor_details(
        &self,
        d: &SurvivorDetails,
        mechanical_open: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (label, color) = signal_label(d.candidate.signal_kind);
        let mut gates = div().flex().flex_wrap().gap_1p5();
        if d.edited {
            gates = gates.child(
                div()
                    .debug_selector(|| "arch-survivor-edited".to_owned())
                    .p_2()
                    .rounded_md()
                    .bg(theme::red().opacity(0.10))
                    .border_l_2()
                    .border_color(theme::red())
                    .text_size(px(12.))
                    .child(
                        "This worktree was edited after the gates and reviewers passed it, so \
                         the changes below are not what they checked. Apply and Dismiss are \
                         unavailable, so the edits are not lost: use Open Worktree to undo \
                         them, then open this review again.",
                    ),
            );
        }
        for g in d.gates().iter().filter(|_| !d.edited) {
            gates = gates.child(
                pill(
                    format!("Gate {} {}", g.number, if g.passed { "✓" } else { "✗" }),
                    if g.passed { theme::green() } else { theme::red() },
                )
                .id(SharedString::from(format!("arch-gate-{}", g.number))),
            );
        }
        if d.gates().is_empty() && !d.edited {
            gates = gates.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child("The run report is gone; the receipt says all five gates passed."),
            );
        }
        let mut header = card()
            .id("arch-survivor-header")
            .debug_selector(|| "arch-survivor-header".to_owned())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::Sprout).with_size(px(16.)).text_color(theme::green()),
                    )
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(d.title.clone()),
                    )
                    .child(pill(label, color)),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::subtext())
                    .child(d.candidate.evidence.clone()),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .text_size(px(11.))
                    .text_color(theme::overlay())
                    .child(self.churn(d.candidate.recent_commits))
                    .child(format!("Base {}", &d.base[..d.base.len().min(10)]))
                    .child(short_name(&d.worktree.to_string_lossy())),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .child(div().text_color(theme::overlay()).child("ratchet.json"))
                    .child(div().text_color(theme::teal()).child(d.ratchet_delta.clone())),
            )
            .child(gates);
        let asks = d.asks();
        if !asks.is_empty() {
            header = header.child(section_title("ASK FIRST"));
            for (i, f) in asks.iter().enumerate() {
                header = header.child(Self::render_ask(i, f));
            }
        }

        let changes = &d.changes;
        let mut col = div().flex().flex_col().gap_3().child(header);
        col = col.child(section_title(format!("SEMANTIC CHANGES  {}", changes.semantic.len())));
        if changes.semantic.is_empty() {
            col = col.child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("None: every change is a verified move or a path-only import edit."),
            );
        }
        for (i, (path, patch)) in changes.semantic.iter().enumerate() {
            let target = file_target(path, &changes.deleted);
            col =
                col.child(self.render_patch(format!("arch-semantic-{i}"), path, target, patch, cx));
        }
        let mechanical = changes.moves.len() + changes.imports.len();
        col = col.child(
            div()
                .id("arch-mechanical-toggle")
                .debug_selector(|| "arch-mechanical-toggle".to_owned())
                .p_2()
                .rounded_md()
                .bg(theme::mantle())
                .border_1()
                .border_color(theme::surface0())
                .cursor_pointer()
                .hover(|s| s.bg(theme::surface0()))
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(12.))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Page::Survivor(page) = &mut this.page {
                        page.mechanical_open = !page.mechanical_open;
                        cx.notify();
                    }
                }))
                .child(
                    Icon::new(if mechanical_open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .with_size(px(12.)),
                )
                .child(format!(
                    "{} verified moves · {} path-only import updates",
                    changes.moves.len(),
                    changes.import_updates
                ))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::overlay())
                        .child("AST-hash checked; collapsed"),
                ),
        );
        if mechanical_open && mechanical > 0 {
            for (i, (label, code)) in changes.moves.iter().enumerate() {
                let target = changes
                    .move_targets
                    .get(i)
                    .map(|(path, line)| (path.clone(), u32::try_from(*line).ok()));
                col =
                    col.child(self.render_patch(format!("arch-move-{i}"), label, target, code, cx));
            }
            for (i, (path, patch)) in changes.imports.iter().enumerate() {
                let target = file_target(path, &changes.deleted);
                col = col.child(self.render_patch(
                    format!("arch-import-{i}"),
                    path,
                    target,
                    patch,
                    cx,
                ));
            }
        }
        col.into_any_element()
    }

    fn render_ask(index: usize, f: &Finding) -> AnyElement {
        let mut c = div()
            .id(SharedString::from(format!("arch-ask-{index}")))
            .p_2p5()
            .rounded_sm()
            .bg(theme::yellow().opacity(0.08))
            .border_l_2()
            .border_color(theme::yellow())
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
                            .text_size(px(12.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child(f.title.clone()),
                    )
                    .children(f.check.as_ref().map(|k| {
                        pill(
                            match k.harm {
                                Harm::Serious => "Serious",
                                Harm::Limited => "Limited",
                                Harm::Unrated => "Unrated",
                            },
                            theme::yellow(),
                        )
                    })),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::subtext())
                    .child(f.failure_scenario.clone()),
            );
        if let Some(check) = &f.check {
            let (quote, _) = asked_about(check);
            if !quote.is_empty() {
                c = c.child(div().text_size(px(11.)).child(format!("\"{quote}\"")));
            }
            c = c.child(
                div().text_size(px(11.)).text_color(theme::subtext()).child(written_at(check)),
            );
            if let Some(serious) = serious_if_left(check) {
                c = c.child(div().text_size(px(11.)).text_color(theme::red()).child(serious));
            }
        }
        c.into_any_element()
    }

    /// "N commits in D days", over the repository's configured window.
    fn churn(&self, commits: usize) -> String {
        match &self.health {
            Load::Ready(h) => format!("{commits} commits in {} days", h.hotspot_window_days),
            _ => format!("{commits} recent commits"),
        }
    }

    /// A patch with its title, linked to `target` (file and line) when the
    /// file is there to open.
    fn render_patch(
        &self,
        id: String,
        title: &str,
        target: Option<(String, Option<u32>)>,
        patch: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let worktree = match &self.page {
            Page::Survivor(p) => p.tree.clone(),
            _ => self.root.clone(),
        };
        let mut lines = div()
            .p_2()
            .bg(theme::crust())
            .font_family(theme::mono_font())
            .text_size(px(11.))
            .flex()
            .flex_col();
        for l in patch.lines() {
            let color = if l.starts_with("+++") || l.starts_with("---") {
                theme::overlay()
            } else if l.starts_with('+') {
                theme::green()
            } else if l.starts_with('-') {
                theme::red()
            } else if l.starts_with("@@") {
                theme::blue()
            } else {
                theme::subtext()
            };
            lines = lines.child(div().whitespace_nowrap().text_color(color).child(l.to_owned()));
        }
        div()
            .id(SharedString::from(id.clone()))
            .rounded_md()
            .border_1()
            .border_color(theme::surface0())
            .overflow_hidden()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .bg(theme::mantle())
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::FileCode).with_size(px(12.)))
                    .child(match target {
                        Some((path, line)) => div()
                            .id(SharedString::from(format!("{id}-link")))
                            .cursor_pointer()
                            .text_size(px(12.))
                            .font_family(theme::mono_font())
                            .text_color(theme::link())
                            .hover(|s| s.underline())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(ArchitectureViewEvent::OpenFile {
                                    worktree: worktree.clone(),
                                    path: path.clone(),
                                    line,
                                });
                            }))
                            .child(title.to_owned()),
                        // Deleted: only the base has it, so there is nothing to open.
                        None => div()
                            .id(SharedString::from(format!("{id}-link")))
                            .text_size(px(12.))
                            .font_family(theme::mono_font())
                            .text_color(theme::subtext())
                            .child(format!("{title} (deleted)")),
                    }),
            )
            .child(
                div().id(SharedString::from(format!("{id}-body"))).overflow_x_scroll().child(lines),
            )
            .into_any_element()
    }
}

/// Where a file's patch links: the file, unless the change deletes it.
fn file_target(path: &str, deleted: &[String]) -> Option<(String, Option<u32>)> {
    (!deleted.iter().any(|d| d == path)).then(|| (path.to_owned(), None))
}

impl Render for ArchitectureView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(text) = self.pending_text.take() {
            self.editor.update(cx, |e, cx| e.set_value(text, window, cx));
        }
        self.sync_policy_text(cx);
        let body = match &self.page {
            Page::Checking => self.render_centered(
                div().text_size(px(12.)).text_color(theme::overlay()).child("Loading…"),
            ),
            Page::Uninitialized => self.render_uninitialized(cx),
            Page::Proposing { refine } => self.render_proposing(*refine),
            Page::Proposal(p) => self.render_proposal(p, cx),
            Page::Dashboard => self.render_dashboard(cx),
            Page::Survivor(p) => self.render_survivor(p, cx),
        };
        let centered =
            matches!(self.page, Page::Checking | Page::Uninitialized | Page::Proposing { .. });
        let mut content = div().flex().flex_col().gap_3().p_4();
        if let Some(messages) = self.render_messages(cx) {
            content = content.child(messages);
        }
        div()
            .id("architecture-view")
            .debug_selector(|| "architecture-view".to_owned())
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .text_color(theme::text())
            .child(self.render_header(cx))
            .child(if centered {
                div().flex_1().flex().flex_col().child(content).child(body).into_any_element()
            } else {
                div()
                    .id("architecture-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(content.child(body))
                    .into_any_element()
            })
    }
}

#[cfg(test)]
mod tests;
