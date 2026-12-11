//! The PR Comprehension Workbench inside PR Review: the agent-built
//! guide (orientation brief, guided chapters, line-anchored notes), Ask
//! about a line or chapter, pinned answers, the one-hop "wired into" blast
//! radius, and the post-pass critique and quiz.
//!
//! The pieces are drawn by `pr_review_guide` and `pr_review_panels`;
//! this module keeps their state on the view and carries out what their
//! callbacks ask. Everything that runs an agent, `git grep` or a language
//! server runs on a background executor.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt as _;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Context, ScrollHandle, SharedString, Task, Window, div, px};
use tempest_core::config::{PathResolver, Paths};
use tempest_core::diff::{Row, RowKind};
use tempest_core::pr::blast_radius::{self, PrBlastRadius};
use tempest_core::pr::review::{self, DetailState, DiffSide};
use tempest_core::pr::review_sessions;
use tempest_core::pr::review_state::{self, PrReviewState, ReviewTelemetryEvent};
use tempest_core::pr::signals;
use tempest_core::pr::understanding::{
    self, AgentContext, AnchoredNote, AskRequest, CritiqueFinding, GuideChapter, GuideRequest,
    ReviewAgentKind, ReviewGuideV1,
};
use tempest_core::pr::unified_diff::{DiffFile, parse_unified_diff_raw};
use tempest_core::review_stats;
use tempest_core::secrets::{MacKeychain, SecretStore};
use tempest_core::time::now_ms;
use tempest_core::types::PaneTabKind;

use super::{InlineComposer, Page, PrRef, PrReviewEvent, PrReviewView, PreparedDiff};
use crate::pr_review_guide::{
    self as guide_ui, BriefCallbacks, BriefDepth, DiagramViewState, DiagramZoom, InlineDiagram,
    NoteCallbacks, PostPassCallbacks, PostPassTab, QuizProgress,
};
use crate::pr_review_panels::{self as panels, AskCallbacks, AskStatus, AskTarget, BlastCallbacks};
use tempest_ui::mermaid_render;
use tempest_ui::theme;
use tempest_ui::widgets::button;

/// How the Changes sidebar lists files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SidebarMode {
    /// By the guide's chapters, in its reading order.
    Guided,
    /// Every file in diff order.
    AllFiles,
}

/// A note with the id its card is drawn under.
pub(super) type PlacedNote = (String, AnchoredNote);

/// Case-insensitive key for per-PR background workbench state, matching the
/// on-disk guide cache.
type PrKey = (String, String, u64);

fn pr_key(pr: &PrRef) -> PrKey {
    (pr.0.to_ascii_lowercase(), pr.1.to_ascii_lowercase(), pr.2)
}

/// An in-flight user-initiated guide build for one pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GuideBuild {
    pub id: u64,
    pub agent: ReviewAgentKind,
    /// Human-readable live status while a guide build is in flight.
    pub progress: Option<String>,
    /// True during a fresh build until the orientation brief pass finishes, so
    /// the Guide tab does not appear with a placeholder orientation if chapters arrive first.
    pub brief_building: bool,
    /// True during a fresh build while the post-pass (critique & quiz) is still
    /// finishing in the background.
    pub post_pass_building: bool,
}

/// The workbench's state for the pull request that is chosen. `reset`
/// puts it back as it is for a pull request seen for the first time.
pub(super) struct Workbench {
    /// The agents installed here, once looked for.
    pub agents: Vec<ReviewAgentKind>,
    pub agents_resolved: bool,
    pub guide_agent: Option<ReviewAgentKind>,
    pub guide: Option<Result<Rc<ReviewGuideV1>, String>>,
    /// Bumped whenever the guide or whether notes show changes, so the
    /// diff list's cached layout places notes again.
    pub notes_gen: u64,
    /// In-flight user-initiated guide builds, keyed by pull request so
    /// switching to another review lets them finish in the background.
    pub building_guides: HashMap<PrKey, GuideBuild>,
    pub next_guide_build_id: u64,
    /// Failure from a background guide build for a pull request that had no
    /// prior guide, shown if the reviewer returns to it.
    pub guide_errors: HashMap<PrKey, String>,
    /// Counts PR switches so stale cached-guide disk loads are ignored.
    pub guide_request: u64,
    #[cfg(test)]
    pub guide_build_gates:
        HashMap<PrKey, std::collections::VecDeque<futures::channel::oneshot::Receiver<()>>>,
    /// The raw unified diff the shown diff was parsed from.
    pub diff_text: Arc<str>,
    pub brief_depth: BriefDepth,
    pub sidebar_mode: SidebarMode,
    /// The sidebar has been put in guided mode (or the reviewer chose a
    /// mode), so a later load of the same guide leaves it as it is.
    pub sidebar_settled: bool,
    pub critical_path_only: bool,
    pub selected_chapter: Option<String>,
    pub show_notes: bool,
    pub show_traced_example: bool,
    /// The critique and quiz stay held back until the reviewer asks.
    pub post_pass_open: bool,
    pub post_pass_tab: PostPassTab,
    pub quiz_progress: QuizProgress,
    pub ask_target: Option<AskTarget>,
    /// Which side of the diff the asked-about line is on.
    pub ask_side: DiffSide,
    pub ask_last_question: String,
    pub ask_status: AskStatus,
    pub ask_request: u64,
    pub blast_radius: Option<PrBlastRadius>,
    /// Head commit OID that `blast_radius` was computed for, so a moved head
    /// never feeds stale callers/tests into a newer guide.
    pub blast_radius_head: Option<String>,
    /// True while `load_blast_radius` is scanning the checkout, so `build_guide`
    /// avoids starting a competing duplicate `git grep`.
    pub blast_radius_loading: bool,
    pub blast_request: u64,
    pub blast_expanded: bool,
    /// File indices whose blast radius a language server has refined.
    pub lsp_blast_loaded: HashSet<usize>,
    pub lsp_blast_loading: Option<usize>,
    /// A place to show once the diff has loaded: path, line.
    pub pending_jump: Option<(String, Option<usize>)>,
    /// Inline rasterized state of the active guide's Mermaid diagram.
    pub diagram_render: InlineDiagram,
    /// `(hash(mermaid), is_light)` key for the current `diagram_render`.
    pub diagram_key: Option<(u64, bool)>,
    pub diagram_expanded: bool,
    pub diagram_zoom: DiagramZoom,
    pub diagram_scroll: ScrollHandle,
    pub diagram_request: u64,
    pub diagram_task: Option<Task<()>>,
    /// Background pre-build state (survives switching between PRs).
    pub prebuild_running: bool,
    pub prebuild_progress: Option<(usize, usize)>,
    pub prebuild_gen: u64,
    pub prebuild_ready: HashSet<(String, String, u64)>,
}

impl Default for Workbench {
    fn default() -> Self {
        Self {
            agents: Vec::new(),
            agents_resolved: false,
            guide_agent: None,
            guide: None,
            notes_gen: 0,
            building_guides: HashMap::new(),
            next_guide_build_id: 0,
            guide_errors: HashMap::new(),
            guide_request: 0,
            #[cfg(test)]
            guide_build_gates: HashMap::new(),
            diff_text: Arc::from(""),
            brief_depth: BriefDepth::Standard,
            sidebar_mode: SidebarMode::AllFiles,
            sidebar_settled: false,
            critical_path_only: false,
            selected_chapter: None,
            show_notes: true,
            show_traced_example: false,
            post_pass_open: false,
            post_pass_tab: PostPassTab::Critique,
            quiz_progress: QuizProgress::default(),
            ask_target: None,
            ask_side: DiffSide::Right,
            ask_last_question: String::new(),
            ask_status: AskStatus::Idle,
            ask_request: 0,
            blast_radius: None,
            blast_radius_head: None,
            blast_radius_loading: false,
            blast_request: 0,
            blast_expanded: false,
            lsp_blast_loaded: HashSet::new(),
            lsp_blast_loading: None,
            pending_jump: None,
            diagram_render: InlineDiagram::Loading,
            diagram_key: None,
            diagram_expanded: false,
            diagram_zoom: DiagramZoom::default(),
            diagram_scroll: ScrollHandle::new(),
            diagram_request: 0,
            diagram_task: None,
            prebuild_running: false,
            prebuild_progress: None,
            prebuild_gen: 0,
            prebuild_ready: HashSet::new(),
        }
    }
}

impl Workbench {
    /// Forget everything about the pull request that was chosen; keep the
    /// agents found and the reviewer's choices of how to look.
    pub fn reset(&mut self) {
        let fresh = Self {
            agents: std::mem::take(&mut self.agents),
            agents_resolved: self.agents_resolved,
            guide_agent: self.guide_agent,
            notes_gen: self.notes_gen + 1,
            building_guides: std::mem::take(&mut self.building_guides),
            next_guide_build_id: self.next_guide_build_id,
            guide_errors: std::mem::take(&mut self.guide_errors),
            guide_request: self.guide_request + 1,
            #[cfg(test)]
            guide_build_gates: std::mem::take(&mut self.guide_build_gates),
            ask_request: self.ask_request + 1,
            blast_request: self.blast_request + 1,
            diagram_request: self.diagram_request + 1,
            brief_depth: self.brief_depth,
            show_notes: self.show_notes,
            prebuild_running: self.prebuild_running,
            prebuild_progress: self.prebuild_progress,
            prebuild_gen: self.prebuild_gen,
            prebuild_ready: std::mem::take(&mut self.prebuild_ready),
            ..Self::default()
        };
        *self = fresh;
    }

    pub fn loaded_guide(&self) -> Option<&Rc<ReviewGuideV1>> {
        match &self.guide {
            Some(Ok(guide)) => Some(guide),
            _ => None,
        }
    }

    pub fn guide_build(&self, pr: &PrRef) -> Option<GuideBuild> {
        self.building_guides.get(&pr_key(pr)).cloned()
    }

    pub fn is_building_guide(&self, pr: &PrRef) -> bool {
        self.building_guides.contains_key(&pr_key(pr))
    }

    pub fn start_guide_build(
        &mut self,
        pr: &PrRef,
        agent: ReviewAgentKind,
        progress: Option<String>,
        brief_building: bool,
        post_pass_building: bool,
    ) -> GuideBuild {
        self.next_guide_build_id += 1;
        let build = GuideBuild {
            id: self.next_guide_build_id,
            agent,
            progress,
            brief_building,
            post_pass_building,
        };
        let key = pr_key(pr);
        self.building_guides.insert(key.clone(), build.clone());
        self.guide_errors.remove(&key);
        if matches!(self.guide, Some(Err(_))) {
            self.guide = None;
        }
        build
    }

    pub fn guide_error(&self, pr: &PrRef) -> Option<&str> {
        self.guide_errors.get(&pr_key(pr)).map(String::as_str)
    }

    pub fn clear_guide_error(&mut self, pr: &PrRef) {
        self.guide_errors.remove(&pr_key(pr));
    }

    pub fn mark_guide_ready(&mut self, pr: &PrRef) {
        self.prebuild_ready.insert(pr_key(pr));
    }

    pub fn is_guide_ready(&self, pr: &PrRef) -> bool {
        self.prebuild_ready.contains(&pr_key(pr))
    }

    #[cfg(test)]
    pub fn push_guide_build_gate(
        &mut self,
        pr: &PrRef,
        gate: futures::channel::oneshot::Receiver<()>,
    ) {
        self.guide_build_gates.entry(pr_key(pr)).or_default().push_back(gate);
    }

    #[cfg(test)]
    fn take_guide_build_gate(
        &mut self,
        pr: &PrRef,
    ) -> Option<futures::channel::oneshot::Receiver<()>> {
        self.guide_build_gates.get_mut(&pr_key(pr)).and_then(|q| q.pop_front())
    }

    /// The agents to choose between: those installed, or all of them
    /// before they have been looked for (or when none is).
    pub fn agent_choices(&self) -> Vec<ReviewAgentKind> {
        if self.agents.is_empty() { ReviewAgentKind::ALL.to_vec() } else { self.agents.clone() }
    }

    pub fn agent(&self) -> ReviewAgentKind {
        self.guide_agent.unwrap_or_else(|| self.agent_choices()[0])
    }

    /// The chapters the sidebar lists: all, or with the five-minute filter
    /// those on the critical path.
    pub fn visible_chapters(&self) -> Vec<&GuideChapter> {
        let Some(guide) = self.loaded_guide() else {
            return Vec::new();
        };
        guide
            .chapters
            .iter()
            .filter(|chapter| !self.critical_path_only || chapter.on_critical_path)
            .collect()
    }

    pub fn guided(&self) -> bool {
        self.sidebar_mode == SidebarMode::Guided
            && self.loaded_guide().is_some_and(|guide| !guide.chapters.is_empty())
    }
}

/// Where `note` sits among `rows` (unified) or `pairs` (split): the row
/// showing its line on its side.
fn note_row(
    note: &AnchoredNote,
    rows: Option<&[Row]>,
    prepared: &PreparedDiff,
    side_by_side: bool,
) -> Option<usize> {
    if note.line == 0 {
        return None;
    }
    let line = Some(note.line);
    let on_side = |kind: RowKind, old: Option<usize>, new: Option<usize>| match note.side {
        DiffSide::Left => kind != RowKind::Gap && kind != RowKind::Added && old == line,
        DiffSide::Right => kind != RowKind::Gap && kind != RowKind::Removed && new == line,
    };
    if side_by_side {
        prepared.pairs.iter().position(|(left, right)| match note.side {
            DiffSide::Left => left.as_ref().is_some_and(|r| on_side(r.kind, r.old_line, None)),
            DiffSide::Right => right.as_ref().is_some_and(|r| on_side(r.kind, None, r.new_line)),
        })
    } else {
        rows?.iter().position(|row| on_side(row.kind, row.old_line, row.new_line))
    }
}

/// About a dozen lines of the diff around `index`, marked as a patch is.
fn snippet_around(rows: &[Row], index: usize) -> String {
    let start = index.saturating_sub(6);
    let end = (index + 7).min(rows.len());
    rows[start..end]
        .iter()
        .filter(|row| row.kind != RowKind::Gap)
        .map(|row| {
            let mark = match row.kind {
                RowKind::Added => '+',
                RowKind::Removed => '-',
                _ => ' ',
            };
            format!("{mark}{}", row.text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The line's row in a raw diff file.
fn raw_row_for_line(rows: &[Row], side: DiffSide, line: usize) -> Option<usize> {
    rows.iter().position(|row| match side {
        DiffSide::Left => row.kind != RowKind::Added && row.old_line == Some(line),
        DiffSide::Right => row.kind != RowKind::Removed && row.new_line == Some(line),
    })
}

/// Live messages streamed from a background guide build back to the view.
pub(super) enum GuideBuildMessage {
    Stage(String),
    BlastRadius { head_oid: String, radius: PrBlastRadius },
    Progress(understanding::GuideProgress),
    Done(Result<ReviewGuideV1, String>),
}

/// Human-readable progress message for a partially completed parallel build.
fn progress_status_label(
    agent: ReviewAgentKind,
    progress: &understanding::GuideProgress,
) -> String {
    let name = agent.display_name();
    match (progress.brief_done, progress.chapters_done, progress.post_pass_done) {
        (true, false, false) => {
            format!("{name}: orientation ready — building chapters & post-pass…")
        }
        (true, false, true) => {
            format!("{name}: orientation & post-pass ready — building chapters…")
        }
        (false, true, false) => {
            format!("{name}: chapters ready — building orientation & post-pass…")
        }
        (false, true, true) => {
            format!("{name}: chapters & post-pass ready — building orientation…")
        }
        (true, true, false) => {
            format!("{name}: orientation & chapters ready — finishing critique & quiz…")
        }
        (false, false, true) => {
            format!("{name}: critique & quiz ready — building orientation & chapters…")
        }
        _ => format!("{name} is finishing the guide…"),
    }
}

/// Fetch head OID and commit messages in parallel first, then fetch the
/// unified diff after the head is known so the diff can never be older than
/// the head OID stamped onto the cached guide.
#[allow(clippy::type_complexity)]
fn fetch_pr_inputs_parallel(
    tools: &tempest_core::pr::Tools,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<
    (
        String,
        Arc<str>,
        Vec<DiffFile>,
        Vec<review_state::FileDigest>,
        signals::DiffSignals,
        Vec<String>,
    ),
    String,
> {
    let (head_res, commits) = std::thread::scope(|scope| {
        let head_t = scope.spawn(|| review::fetch_head_oid(tools, owner, repo, number));
        let commits_t = scope.spawn(|| review::fetch_commit_messages(tools, owner, repo, number));
        (
            head_t.join().unwrap_or_else(|_| Err("Head fetch panicked.".to_owned())),
            commits_t.join().unwrap_or_default(),
        )
    });
    let head = head_res?;
    let text = review::fetch_diff(tools, owner, repo, number)?;
    let files = parse_unified_diff_raw(&text);
    let digests = files.iter().map(review_state::digest_file).collect();
    let signals = signals::analyze_diff(&files);
    Ok((head, Arc::from(text.as_str()), files, digests, signals, commits))
}

fn agent_secrets() -> Option<MacKeychain> {
    MacKeychain::from_env().ok()
}

impl PrReviewView {
    // --- Agents ---

    /// Look, off the main thread, for the agents a guide can be built with.
    pub(super) fn resolve_guide_agents(&mut self, cx: &mut Context<Self>) {
        let config = self.config.clone();
        cx.spawn(async move |this, cx| {
            let agents = cx
                .background_executor()
                .spawn(async move {
                    ReviewAgentKind::available_agents(&config, &PathResolver::default())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let wb = &mut this.workbench;
                wb.agents_resolved = true;
                if wb.guide_agent.is_none_or(|agent| !agents.is_empty() && !agents.contains(&agent))
                {
                    wb.guide_agent = agents.first().copied();
                }
                wb.agents = agents;
                cx.notify();
            });
        })
        .detach();
    }

    /// Where an agent is run: the pull request's worktree, else its
    /// repository, else the data folder.
    fn agent_cwd(&self) -> PathBuf {
        self.local_worktree_path()
            .map(PathBuf::from)
            .or_else(|| self.local_repo_path())
            .or_else(|| self.paths.as_ref().map(|paths| paths.root().to_path_buf()))
            .unwrap_or_else(std::env::temp_dir)
    }

    /// Whether review comments can be left: the pull request is open and
    /// the diff shown is of its head commit.
    pub(super) fn can_comment_on_pr(&self) -> bool {
        let (Some(Ok(shown)), Some(Ok(detail))) = (&self.diff, &self.detail) else {
            return false;
        };
        matches!(detail.state, DetailState::Open | DetailState::Draft)
            && review::is_commit_oid(&shown.head_oid)
            && (detail.head_ref_oid.is_empty() || detail.head_ref_oid == shown.head_oid)
    }

    /// Whether the pull request is open (or a draft), so a review can be
    /// left on it once its diff is there.
    pub(super) fn pr_is_open(&self) -> bool {
        matches!(&self.detail, Some(Ok(detail))
            if matches!(detail.state, DetailState::Open | DetailState::Draft))
    }

    /// The head commit the shown diff (or else the details) is at.
    pub(super) fn current_head_oid(&self) -> String {
        match (&self.diff, &self.detail) {
            (Some(Ok(shown)), _) if !shown.head_oid.is_empty() => shown.head_oid.clone(),
            (_, Some(Ok(detail))) => detail.head_ref_oid.clone(),
            _ => String::new(),
        }
    }

    // --- The guide ---

    /// Show `guide`, in the guided sidebar when it was built for this head.
    pub(super) fn set_guide(&mut self, guide: ReviewGuideV1, guided: bool, cx: &mut Context<Self>) {
        let same_head = self
            .workbench
            .loaded_guide()
            .is_some_and(|old| old.head_oid == guide.head_oid && old.number == guide.number);
        if !same_head {
            self.workbench.quiz_progress = QuizProgress::default();
        }
        let has_chapters = !guide.chapters.is_empty();
        let first_chapter = guide.chapters.first().map(|chapter| chapter.id.clone());
        self.workbench.guide = Some(Ok(Rc::new(guide)));
        self.workbench.notes_gen += 1;
        if guided && has_chapters {
            self.workbench.sidebar_mode = SidebarMode::Guided;
            self.workbench.sidebar_settled = true;
        }
        if self
            .workbench
            .selected_chapter
            .as_ref()
            .is_none_or(|id| !self.workbench.visible_chapters().iter().any(|c| &c.id == id))
        {
            self.workbench.selected_chapter = first_chapter;
        }
        if let Some(selected) = self.selected.clone() {
            self.workbench.clear_guide_error(&selected);
            if !self.workbench.is_building_guide(&selected) {
                self.workbench.mark_guide_ready(&selected);
            }
        }
        self.thread_cache = None;
        self.remeasure_diff_all();
        self.sync_diagram_render(cx);
        cx.notify();
    }

    pub(super) fn active_guide_build(&self) -> Option<GuideBuild> {
        self.selected.as_ref().and_then(|pr| self.workbench.guide_build(pr))
    }

    /// Whether the dedicated Guide tab should be shown for the selected PR:
    /// a guide has been generated (and, on a fresh streaming build, its
    /// orientation brief pass has finished).
    pub(super) fn has_guide_page(&self) -> bool {
        self.workbench.loaded_guide().is_some()
            && !self.active_guide_build().is_some_and(|b| b.brief_building)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_guide_build(
        &mut self,
        target: PrRef,
        build_id: u64,
        agent: ReviewAgentKind,
        build_started: Instant,
        incremental: bool,
        had_guide: bool,
        chapters_opened: bool,
        built: Result<ReviewGuideV1, String>,
        cx: &mut Context<Self>,
    ) {
        let key = pr_key(&target);
        if self.workbench.building_guides.get(&key).is_some_and(|b| b.id == build_id) {
            self.workbench.building_guides.remove(&key);
        } else {
            return;
        }

        let pr_slug = format!("{}/{}#{}", target.0, target.1, target.2);
        let is_selected = self.selected.as_ref().is_some_and(|sel| pr_key(sel) == key);

        match built {
            Ok(guide) => {
                self.workbench.guide_errors.remove(&key);
                self.workbench.mark_guide_ready(&target);
                self.record_telemetry(
                    ReviewTelemetryEvent::GuideBuilt {
                        pr: pr_slug.clone(),
                        head_oid: guide.head_oid.clone(),
                        agent: guide.agent_used.clone(),
                        chapters: guide.chapters.len(),
                        grounded: guide.verification.grounded_claims,
                        ungrounded: guide.verification.ungrounded_claims,
                        duration_ms: Some(build_started.elapsed().as_millis() as u64),
                        incremental: incremental || guide.interdiff_update.is_some(),
                        unplaced_hunks: guide.verification.unplaced_hunks_added,
                        rejected_quotes: guide.verification.rejected_quotes,
                        unexplained_files: guide.intent_map.unexplained_files.len(),
                        has_diagram: guide.diagram.is_some(),
                        critique_count: guide.post_pass.critique.len(),
                        quiz_count: guide.post_pass.quiz.len(),
                        ts_ms: now_ms(),
                    },
                    cx,
                );
                if is_selected {
                    let current_head = self.current_head_oid();
                    let matches_current_head =
                        !current_head.is_empty() && guide.head_oid == current_head;
                    let already_has_current_guide = !current_head.is_empty()
                        && self
                            .workbench
                            .loaded_guide()
                            .is_some_and(|shown| shown.head_oid == current_head);
                    if !already_has_current_guide || matches_current_head {
                        let enter_guided = matches_current_head
                            && (!chapters_opened || self.workbench.loaded_guide().is_none());
                        if !incremental && enter_guided && self.composer.is_none() {
                            self.workbench.selected_chapter = None;
                        }
                        self.set_guide(guide, enter_guided, cx);
                        if matches_current_head {
                            if self.composer.is_some() {
                                if let Some(path) = self.current_diff_file_path() {
                                    self.sync_chapter_to_file(&path);
                                }
                            } else if !incremental && enter_guided {
                                self.open_first_chapter_file(cx);
                            }
                        }
                        let msg = if incremental {
                            "Guide updated for new commits"
                        } else {
                            "Guide built"
                        };
                        self.show_toast(msg, false, cx);
                    }
                } else {
                    let msg = if incremental {
                        format!("Guide updated for {pr_slug}")
                    } else {
                        format!("Guide built for {pr_slug}")
                    };
                    self.show_toast(msg, false, cx);
                }
            }
            Err(error) => {
                self.record_telemetry(
                    ReviewTelemetryEvent::GuideFailed {
                        pr: pr_slug.clone(),
                        agent: agent.display_name().to_owned(),
                        duration_ms: build_started.elapsed().as_millis() as u64,
                        error_kind: review_stats::classify_error(&error),
                        ts_ms: now_ms(),
                    },
                    cx,
                );
                if is_selected {
                    if had_guide && self.workbench.loaded_guide().is_some() {
                        self.show_toast(error, true, cx);
                    } else {
                        self.workbench.guide_errors.insert(key, error.clone());
                        if self.page == Page::Guide {
                            self.page = Page::Overview;
                        }
                        if self.page != Page::Overview {
                            self.show_toast(
                                format!("The guide could not be built: {error}"),
                                true,
                                cx,
                            );
                        }
                        self.workbench.guide = Some(Err(error));
                        self.workbench.notes_gen += 1;
                        self.workbench.selected_chapter = None;
                        self.workbench.sidebar_mode = SidebarMode::AllFiles;
                        self.workbench.sidebar_settled = false;
                        self.thread_cache = None;
                        self.remeasure_diff_all();
                        self.sync_diagram_render(cx);
                    }
                } else {
                    if !had_guide {
                        self.workbench.guide_errors.insert(key, error.clone());
                    }
                    self.show_toast(format!("Guide for {pr_slug} failed: {error}"), true, cx);
                }
            }
        }
        cx.notify();
    }

    /// Incrementally update a stale guide for only the files that changed since
    /// the previous guide's commit, preserving untouched chapters.
    pub(super) fn update_guide_interdiff(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.selected.clone() else {
            return;
        };
        if self.workbench.is_building_guide(&target) {
            return;
        }
        let Some(previous) = self.workbench.loaded_guide().map(|g| (**g).clone()) else {
            return self.build_guide(cx);
        };
        let Some(Ok(detail)) = &self.detail else {
            return self.show_toast("The pull request has not loaded yet.", true, cx);
        };
        let Some(paths) = self.paths.clone() else {
            return self.show_toast("PR Review has no data folder to keep a guide in.", true, cx);
        };
        let mut detail = detail.clone();
        let shown = match &self.diff {
            Some(Ok(shown)) if !self.workbench.diff_text.is_empty() => {
                detail.head_ref_oid = shown.head_oid.clone();
                Some((
                    self.workbench.diff_text.clone(),
                    shown.files.iter().map(|f| (**f).clone()).collect::<Vec<DiffFile>>(),
                    self.digests.clone(),
                    self.signals.clone(),
                ))
            }
            _ => None,
        };
        let changed_paths: HashSet<String> = match &self.diff {
            Some(Ok(shown)) => shown
                .files
                .iter()
                .enumerate()
                .filter(|(idx, _)| {
                    self.interdiff.file_statuses.get(*idx).copied()
                        == Some(review_state::FileReviewStatus::ChangedSinceLastLook)
                })
                .map(|(_, f)| f.path.clone())
                .collect(),
            _ => HashSet::new(),
        };
        let agent = self.workbench.agent();
        let build_started = Instant::now();
        let build = self.workbench.start_guide_build(
            &target,
            agent,
            Some(format!("{} is updating the guide for new commits…", agent.display_name())),
            false,
            false,
        );
        let existing_blast = if shown.is_some()
            && self.workbench.blast_radius_head.as_deref() == Some(detail.head_ref_oid.as_str())
        {
            self.workbench.blast_radius.clone()
        } else {
            None
        };
        #[cfg(test)]
        let gate = self.workbench.take_guide_build_gate(&target);
        let (tools, config, runner, cwd) =
            (self.tools.clone(), self.config.clone(), self.agent_runner.clone(), self.agent_cwd());
        cx.spawn(async move |this, cx| {
            #[cfg(test)]
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            let built = cx
                .background_executor()
                .spawn(async move {
                    let (owner, repo, number) =
                        (detail.owner.clone(), detail.repo.clone(), detail.number);
                    let (diff_text, files, digests, signals, commit_messages) = match shown {
                        Some((diff_text, files, digests, signals)) => {
                            let commits =
                                review::fetch_commit_messages(&tools, &owner, &repo, number);
                            (diff_text, files, digests, signals, commits)
                        }
                        None => {
                            let (head, diff_text, files, digests, signals, commits) =
                                fetch_pr_inputs_parallel(&tools, &owner, &repo, number)?;
                            detail.head_ref_oid = head;
                            (diff_text, files, digests, signals, commits)
                        }
                    };
                    let resolver = PathResolver::default();
                    let secrets = agent_secrets();
                    let context = AgentContext {
                        config: &config,
                        resolver: &resolver,
                        secrets: secrets.as_ref().map(|s| s as &dyn SecretStore),
                        runner: runner.as_ref(),
                    };
                    let guide_request = GuideRequest {
                        detail: &detail,
                        diff_text: &diff_text,
                        files: &files,
                        digests: &digests,
                        signals: &signals,
                        commit_messages: &commit_messages,
                        blast_radius: existing_blast.as_ref(),
                    };
                    understanding::generate_interdiff_guide(
                        &context,
                        agent,
                        &paths,
                        &cwd,
                        &guide_request,
                        &previous,
                        &changed_paths,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.finish_guide_build(
                    target,
                    build.id,
                    agent,
                    build_started,
                    true,
                    true,
                    false,
                    built,
                    cx,
                );
            });
        })
        .detach();
        cx.notify();
    }

    /// Opt-in zero-wait background pre-building for up to 3 triage-ready PRs
    /// in `Needs my review` that do not yet have a cached guide for their head.
    pub(super) fn maybe_start_prebuild(&mut self, cx: &mut Context<Self>) {
        if self.config.pr_guide_prebuild != Some(true) || self.workbench.prebuild_running {
            return;
        }
        let (Some(paths), Some(lists)) = (self.paths.clone(), &self.lists) else {
            return;
        };
        let candidates: Vec<(String, String, u64)> = lists
            .needs_my_review
            .iter()
            .filter(|pr| !pr.is_draft)
            .map(|pr| (pr.owner.clone(), pr.repo.clone(), pr.number))
            .filter(|key| {
                !self.workbench.is_guide_ready(key)
                    && !self.workbench.is_building_guide(key)
                    && self.triage.get(key).is_none_or(|triage| triage.is_ready_for_review())
            })
            .take(3)
            .collect();
        if candidates.is_empty() {
            return;
        }
        self.workbench.prebuild_running = true;
        self.workbench.prebuild_gen += 1;
        let gen_id = self.workbench.prebuild_gen;
        let total = candidates.len();
        self.workbench.prebuild_progress = Some((0, total));
        let (tools, repos, config, runner, agent) = (
            self.tools.clone(),
            self.repos.clone(),
            self.config.clone(),
            self.agent_runner.clone(),
            self.workbench.agent(),
        );
        let fallback_cwd = self.agent_cwd();
        cx.spawn(async move |this, cx| {
            for (idx, (owner, repo, number)) in candidates.into_iter().enumerate() {
                // `None` stops; `Some(true)` skips one whose repository was
                // ignored or whose guide is already being built by hand.
                let key = (owner.clone(), repo.clone(), number);
                let step = this
                    .update(cx, |this, cx| {
                        if this.workbench.prebuild_gen != gen_id
                            || this.config.pr_guide_prebuild != Some(true)
                        {
                            return None;
                        }
                        this.workbench.prebuild_progress = Some((idx + 1, total));
                        cx.notify();
                        Some(
                            this.list_scope().is_ignored(&owner, &repo)
                                || this.workbench.is_building_guide(&key),
                        )
                    })
                    .ok()
                    .flatten();
                match step {
                    None => break,
                    Some(true) => continue,
                    Some(false) => {}
                }
                let (tools, repos, config, runner, paths, fallback_cwd) = (
                    tools.clone(),
                    repos.clone(),
                    config.clone(),
                    runner.clone(),
                    paths.clone(),
                    fallback_cwd.clone(),
                );
                let built = cx
                    .background_executor()
                    .spawn(async move {
                        let head = review::fetch_head_oid(&tools, &owner, &repo, number).ok()?;
                        if let Some(existing) =
                            understanding::load_cached_guide(&paths, &owner, &repo, number, &head)
                        {
                            return Some(existing);
                        }
                        let (detail_res, diff_res, commit_messages) = std::thread::scope(|scope| {
                            let detail_t = scope.spawn(|| {
                                review::fetch_detail(&tools, &repos, &owner, &repo, number)
                            });
                            let diff_t =
                                scope.spawn(|| review::fetch_diff(&tools, &owner, &repo, number));
                            let commits_t = scope.spawn(|| {
                                review::fetch_commit_messages(&tools, &owner, &repo, number)
                            });
                            (
                                detail_t.join().ok().and_then(Result::ok),
                                diff_t.join().ok().and_then(Result::ok),
                                commits_t.join().unwrap_or_default(),
                            )
                        });
                        let mut detail = detail_res?;
                        detail.head_ref_oid = head;
                        let diff_text = diff_res?;
                        let files = parse_unified_diff_raw(&diff_text);
                        let digests: Vec<_> = files.iter().map(review_state::digest_file).collect();
                        let signals = signals::analyze_diff(&files);
                        let scan_path = detail
                            .local
                            .as_ref()
                            .and_then(|l| l.worktree_path.as_ref().map(PathBuf::from))
                            .or_else(|| {
                                detail.local.as_ref().and_then(|l| {
                                    repos
                                        .iter()
                                        .find(|r| r.id == l.repo_id)
                                        .map(|r| PathBuf::from(&r.path))
                                })
                            });
                        let blast_radius = scan_path.as_deref().map(|path| {
                            blast_radius::compute_text_blast_radius_at_commit(
                                &tools,
                                path,
                                &detail.head_ref_oid,
                                &files,
                                &signals,
                            )
                        });
                        let cwd = detail
                            .local
                            .as_ref()
                            .and_then(|l| l.worktree_path.as_ref())
                            .map(PathBuf::from)
                            .unwrap_or(fallback_cwd);
                        let resolver = PathResolver::default();
                        let secrets = agent_secrets();
                        let context = AgentContext {
                            config: &config,
                            resolver: &resolver,
                            secrets: secrets.as_ref().map(|s| s as &dyn SecretStore),
                            runner: runner.as_ref(),
                        };
                        let req = GuideRequest {
                            detail: &detail,
                            diff_text: &diff_text,
                            files: &files,
                            digests: &digests,
                            signals: &signals,
                            commit_messages: &commit_messages,
                            blast_radius: blast_radius.as_ref(),
                        };
                        understanding::generate_guide(&context, agent, &paths, &cwd, &req).ok()
                    })
                    .await;
                if let Some(guide) = built {
                    let _ = this.update(cx, |this, cx| {
                        this.workbench.mark_guide_ready(&key);
                        if this.selected.as_ref() == Some(&key)
                            && this.workbench.loaded_guide().is_none()
                        {
                            this.set_guide(guide, true, cx);
                        }
                        cx.notify();
                    });
                }
            }
            let _ = this.update(cx, |this, cx| {
                if this.workbench.prebuild_gen == gen_id {
                    this.workbench.prebuild_running = false;
                    this.workbench.prebuild_progress = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Ensure the active guide's Mermaid diagram is rasterized inline for the
    /// current light/dark theme, cancelling any stale render.
    pub(super) fn sync_diagram_render(&mut self, cx: &mut Context<Self>) {
        let Some(mermaid) = self
            .workbench
            .loaded_guide()
            .and_then(|g| g.diagram.as_ref())
            .map(|d| d.mermaid.clone())
            .filter(|m| !m.trim().is_empty())
        else {
            self.workbench.diagram_key = None;
            self.workbench.diagram_task = None;
            self.workbench.diagram_render = InlineDiagram::Loading;
            self.workbench.diagram_zoom = DiagramZoom::default();
            self.workbench.diagram_expanded = false;
            self.workbench.diagram_scroll = ScrollHandle::new();
            return;
        };
        let is_light = theme::is_light();
        let mut hasher = DefaultHasher::new();
        mermaid.hash(&mut hasher);
        let key = (hasher.finish(), is_light);
        if self.workbench.diagram_key == Some(key) {
            return;
        }
        let mermaid_changed = self.workbench.diagram_key.is_some_and(|(h, _)| h != key.0);
        self.workbench.diagram_key = Some(key);
        if mermaid_changed {
            self.workbench.diagram_zoom = DiagramZoom::default();
            self.workbench.diagram_expanded = false;
            self.workbench.diagram_scroll = ScrollHandle::new();
        }
        self.workbench.diagram_render = InlineDiagram::Loading;
        self.workbench.diagram_request += 1;
        let request = self.workbench.diagram_request;
        let render_task = mermaid_render::render_mermaid_inline(mermaid, !is_light, cx);
        self.workbench.diagram_task = Some(cx.spawn(async move |this, cx| {
            let result = render_task.await;
            let _ = this.update(cx, |this, cx| {
                if this.workbench.diagram_request != request {
                    return;
                }
                this.workbench.diagram_render = match result {
                    Ok(rendered) => InlineDiagram::Ready {
                        image: rendered.image,
                        width: rendered.width,
                        height: rendered.height,
                    },
                    Err(error) => InlineDiagram::Failed(error),
                };
                this.workbench.diagram_task = None;
                cx.notify();
            });
        }));
    }

    /// Read the newest guide kept for the chosen pull request, so the
    /// Guide tab is ready before the diff is fetched.
    pub(super) fn load_cached_guide(&mut self, cx: &mut Context<Self>) {
        let (Some(paths), Some((owner, repo, number))) =
            (self.paths.clone(), self.selected.clone())
        else {
            return;
        };
        let wanted = self.selected.clone();
        let request = self.workbench.guide_request;
        cx.spawn(async move |this, cx| {
            let cached = cx
                .background_executor()
                .spawn(async move {
                    understanding::load_latest_cached_guide(&paths, &owner, &repo, number)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(guide) = cached else {
                    return;
                };
                if this.selected != wanted
                    || this.workbench.guide_request != request
                    || this.workbench.loaded_guide().is_some()
                {
                    return;
                }
                let head = this.current_head_oid();
                let current = !head.is_empty() && guide.head_oid == head;
                this.set_guide(guide, current, cx);
            });
        })
        .detach();
    }

    /// Build (or rebuild) the guide with the chosen agent.
    pub(super) fn build_guide(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.selected.clone() else {
            return;
        };
        if self.workbench.is_building_guide(&target) {
            return;
        }
        let Some(Ok(detail)) = &self.detail else {
            return self.show_toast("The pull request has not loaded yet.", true, cx);
        };
        let Some(paths) = self.paths.clone() else {
            return self.show_toast("PR Review has no data folder to keep a guide in.", true, cx);
        };
        let mut detail = detail.clone();
        // What is already here is used; what is not is fetched.
        let shown = match &self.diff {
            Some(Ok(shown)) if !self.workbench.diff_text.is_empty() => {
                detail.head_ref_oid = shown.head_oid.clone();
                Some((
                    self.workbench.diff_text.clone(),
                    shown.files.iter().map(|f| (**f).clone()).collect::<Vec<DiffFile>>(),
                    self.digests.clone(),
                    self.signals.clone(),
                ))
            }
            _ => None,
        };
        let agent = self.workbench.agent();
        let had_guide = self.workbench.loaded_guide().is_some();
        let build_started = Instant::now();
        let initial_progress = Some(if shown.is_some() {
            format!("{} is preparing the pull request context…", agent.display_name())
        } else {
            "Fetching pull request diff and commits…".to_owned()
        });
        // On a rebuild we keep the previous complete guide visible until the new
        // build finishes, so neither Brief nor Post-Pass is replaced by a placeholder.
        let build = self.workbench.start_guide_build(
            &target,
            agent,
            initial_progress,
            !had_guide,
            !had_guide,
        );
        #[cfg(test)]
        let gate = self.workbench.take_guide_build_gate(&target);
        let existing_blast = if shown.is_some()
            && self.workbench.blast_radius_head.as_deref() == Some(detail.head_ref_oid.as_str())
        {
            self.workbench.blast_radius.clone()
        } else {
            None
        };
        let blast_already_loading = shown.is_some() && self.workbench.blast_radius_loading;
        let blast_scan_path =
            self.local_worktree_path().map(PathBuf::from).or_else(|| self.local_repo_path());
        let (tools, config, runner, cwd) =
            (self.tools.clone(), self.config.clone(), self.agent_runner.clone(), self.agent_cwd());
        cx.spawn(async move |this, cx| {
            #[cfg(test)]
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<GuideBuildMessage>();
            let bg = cx.background_executor().spawn(async move {
                let result = (|| -> Result<ReviewGuideV1, String> {
                    let (owner, repo, number) =
                        (detail.owner.clone(), detail.repo.clone(), detail.number);
                    let (diff_text, files, digests, signals, commit_messages, computed_blast) =
                        match shown {
                            Some((diff_text, files, digests, signals)) => {
                                let head_oid = detail.head_ref_oid.as_str();
                                let (commits, blast) = std::thread::scope(|scope| {
                                    let commits_t = scope.spawn(|| {
                                        review::fetch_commit_messages(&tools, &owner, &repo, number)
                                    });
                                    let blast_t = scope.spawn(|| {
                                        if existing_blast.is_some() || blast_already_loading {
                                            return None;
                                        }
                                        blast_scan_path.as_deref().map(|scan_path| {
                                            blast_radius::compute_text_blast_radius_at_commit(
                                                &tools, scan_path, head_oid, &files, &signals,
                                            )
                                        })
                                    });
                                    (
                                        commits_t.join().unwrap_or_default(),
                                        blast_t.join().ok().flatten(),
                                    )
                                });
                                (diff_text, files, digests, signals, commits, blast)
                            }
                            None => {
                                let (head, diff_text, files, digests, signals, commits) =
                                    fetch_pr_inputs_parallel(&tools, &owner, &repo, number)?;
                                detail.head_ref_oid = head;
                                let blast = if existing_blast.is_none() {
                                    blast_scan_path.as_deref().map(|scan_path| {
                                        blast_radius::compute_text_blast_radius_at_commit(
                                            &tools,
                                            scan_path,
                                            &detail.head_ref_oid,
                                            &files,
                                            &signals,
                                        )
                                    })
                                } else {
                                    None
                                };
                                (diff_text, files, digests, signals, commits, blast)
                            }
                        };
                    if let Some(radius) = computed_blast.clone() {
                        let _ = tx.unbounded_send(GuideBuildMessage::BlastRadius {
                            head_oid: detail.head_ref_oid.clone(),
                            radius,
                        });
                    }
                    let blast_ref = existing_blast.as_ref().or(computed_blast.as_ref());
                    let _ = tx.unbounded_send(GuideBuildMessage::Stage(format!(
                        "{} is building orientation, chapters & post-pass in parallel…",
                        agent.display_name()
                    )));
                    let resolver = PathResolver::default();
                    let secrets = agent_secrets();
                    let context = AgentContext {
                        config: &config,
                        resolver: &resolver,
                        secrets: secrets.as_ref().map(|s| s as &dyn SecretStore),
                        runner: runner.as_ref(),
                    };
                    let guide_request = GuideRequest {
                        detail: &detail,
                        diff_text: &diff_text,
                        files: &files,
                        digests: &digests,
                        signals: &signals,
                        commit_messages: &commit_messages,
                        blast_radius: blast_ref,
                    };
                    understanding::generate_guide_with_progress(
                        &context,
                        agent,
                        &paths,
                        &cwd,
                        &guide_request,
                        |progress| {
                            let _ = tx.unbounded_send(GuideBuildMessage::Progress(progress));
                        },
                    )
                })();
                let _ = tx.unbounded_send(GuideBuildMessage::Done(result));
            });
            let _bg = bg;
            let mut chapters_opened = false;
            while let Some(msg) = rx.next().await {
                let mut stop = false;
                let _ = this.update(cx, |this, cx| {
                    stop = this.apply_guide_build_message(
                        &target,
                        build.id,
                        msg,
                        agent,
                        build_started,
                        had_guide,
                        &mut chapters_opened,
                        cx,
                    );
                });
                if stop {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// Apply one streamed message from a running guide build. Returns `true`
    /// once the build has reached a terminal state.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_guide_build_message(
        &mut self,
        target: &PrRef,
        build_id: u64,
        msg: GuideBuildMessage,
        agent: ReviewAgentKind,
        build_started: Instant,
        had_guide: bool,
        chapters_opened: &mut bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = pr_key(target);
        if !self.workbench.building_guides.get(&key).is_some_and(|b| b.id == build_id) {
            return true;
        }
        let is_selected = self.selected.as_ref().is_some_and(|sel| pr_key(sel) == key);
        match msg {
            GuideBuildMessage::Stage(label) => {
                if let Some(build) = self.workbench.building_guides.get_mut(&key) {
                    build.progress = Some(label);
                }
                if is_selected {
                    cx.notify();
                }
                false
            }
            GuideBuildMessage::BlastRadius { head_oid, radius } => {
                if is_selected {
                    let current_head = self.current_head_oid();
                    let matches_head = current_head.is_empty() || current_head == head_oid;
                    if matches_head
                        && (self.workbench.blast_radius.is_none()
                            || self.workbench.blast_radius_head.as_deref()
                                != Some(head_oid.as_str()))
                    {
                        self.workbench.blast_radius = Some(radius);
                        self.workbench.blast_radius_head = Some(head_oid);
                        cx.notify();
                    }
                }
                false
            }
            GuideBuildMessage::Progress(progress) => {
                let status = progress_status_label(agent, &progress);
                if let Some(build) = self.workbench.building_guides.get_mut(&key) {
                    build.progress = Some(status);
                    if !had_guide {
                        build.brief_building = !progress.brief_done;
                        build.post_pass_building = !progress.post_pass_done;
                    }
                }
                if !is_selected || had_guide {
                    if is_selected {
                        cx.notify();
                    }
                    return false;
                }
                let current_head = self.current_head_oid();
                let matches_current_head =
                    !current_head.is_empty() && progress.guide.head_oid == current_head;
                if (progress.brief_done || progress.chapters_done) && matches_current_head {
                    let enter_guided = progress.chapters_done && !*chapters_opened;
                    if enter_guided && self.composer.is_none() {
                        self.workbench.selected_chapter = None;
                    }
                    self.set_guide(progress.guide, enter_guided, cx);
                    if enter_guided {
                        *chapters_opened = true;
                        if self.composer.is_some() {
                            if let Some(path) = self.current_diff_file_path() {
                                self.sync_chapter_to_file(&path);
                            }
                        } else {
                            self.open_first_chapter_file(cx);
                        }
                    }
                } else {
                    cx.notify();
                }
                false
            }
            GuideBuildMessage::Done(built) => {
                self.finish_guide_build(
                    target.clone(),
                    build_id,
                    agent,
                    build_started,
                    false,
                    had_guide,
                    *chapters_opened,
                    built,
                    cx,
                );
                true
            }
        }
    }

    /// The path of the diff file currently shown, if any.
    fn current_diff_file_path(&self) -> Option<String> {
        let Some(Ok(shown)) = &self.diff else {
            return None;
        };
        shown.files.get(shown.selected).map(|file| file.path.clone())
    }

    /// The index of a diff file by its path.
    pub(super) fn file_index(&self, path: &str) -> Option<usize> {
        let Some(Ok(shown)) = &self.diff else {
            return None;
        };
        shown.files.iter().position(|file| file.path == path)
    }

    /// Select the first file of the chapter chosen (or the first chapter).
    pub(super) fn open_first_chapter_file(&mut self, cx: &mut Context<Self>) {
        let chapters = self.workbench.visible_chapters();
        let chosen = self
            .workbench
            .selected_chapter
            .as_ref()
            .and_then(|id| chapters.iter().find(|c| &c.id == id))
            .or_else(|| chapters.first())
            .map(|chapter| {
                (
                    chapter.id.clone(),
                    chapter.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>(),
                )
            });
        let Some((id, paths)) = chosen else {
            return;
        };
        self.workbench.selected_chapter = Some(id);
        if let Some(index) = paths.iter().find_map(|path| self.file_index(path)) {
            self.select_diff_file(index, cx);
        }
        cx.notify();
    }

    pub(super) fn select_chapter(&mut self, id: String, cx: &mut Context<Self>) {
        self.workbench.selected_chapter = Some(id);
        self.workbench.show_traced_example = false;
        self.open_first_chapter_file(cx);
    }

    /// Keep the chapter chosen in step with the file in front: the one
    /// chosen if it holds the file, else the first that does.
    pub(super) fn sync_chapter_to_file(&mut self, path: &str) {
        let holds = |chapter: &GuideChapter| chapter.files.iter().any(|f| f.path == path);
        let chapters = self.workbench.visible_chapters();
        let current_holds = self
            .workbench
            .selected_chapter
            .as_ref()
            .and_then(|id| chapters.iter().find(|c| &c.id == id))
            .is_some_and(|chapter| holds(chapter));
        if !current_holds && let Some(chapter) = chapters.into_iter().find(|c| holds(c)) {
            self.workbench.selected_chapter = Some(chapter.id.clone());
        }
    }

    /// Files in the guided sidebar's order: each visible chapter's files
    /// (from `normal`, so filters and mechanical files are respected), then
    /// what no chapter holds unless only the critical path is shown.
    pub(super) fn guided_groups(&self, normal: &[usize]) -> (Vec<(usize, Vec<usize>)>, Vec<usize>) {
        let Some(guide) = self.workbench.loaded_guide() else {
            return (Vec::new(), normal.to_vec());
        };
        let Some(Ok(shown)) = &self.diff else {
            return (Vec::new(), Vec::new());
        };
        let wanted: HashSet<usize> = normal.iter().copied().collect();
        let mut placed = HashSet::new();
        let mut groups = Vec::new();
        for (ci, chapter) in guide.chapters.iter().enumerate() {
            if self.workbench.critical_path_only && !chapter.on_critical_path {
                continue;
            }
            let mut files = Vec::new();
            for chapter_file in &chapter.files {
                if let Some(index) = shown.files.iter().position(|f| f.path == chapter_file.path)
                    && wanted.contains(&index)
                    && !files.contains(&index)
                {
                    files.push(index);
                    placed.insert(index);
                }
            }
            groups.push((ci, files));
        }
        let others = if self.workbench.critical_path_only {
            Vec::new()
        } else {
            normal.iter().copied().filter(|index| !placed.contains(index)).collect()
        };
        (groups, others)
    }

    /// Show a file of the diff at a line, from anywhere in PR Review.
    /// A file the diff does not have is opened in the editor when the pull
    /// request is checked out here.
    pub(super) fn jump_to_path_line(
        &mut self,
        path: &str,
        line: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if self.page != Page::Changes {
            self.show_page(Page::Changes, cx);
        }
        if !matches!(self.diff, Some(Ok(_))) {
            self.workbench.pending_jump = Some((path.to_owned(), line));
            return;
        }
        match self.file_index(path) {
            Some(index) => {
                if self.workbench.guided() {
                    self.sync_chapter_to_file(path);
                }
                self.jump_to_file_line(index, line, cx);
            }
            None => self.open_outside_diff(path, line, false, cx),
        }
    }

    fn open_outside_diff(
        &mut self,
        path: &str,
        line: Option<usize>,
        builtin_only: bool,
        cx: &mut Context<Self>,
    ) {
        match self.local_worktree_path() {
            Some(worktree) => cx.emit(PrReviewEvent::OpenFile {
                worktree,
                path: path.to_owned(),
                line,
                builtin_only,
            }),
            None => {
                let msg = if builtin_only {
                    "Check out this pull request locally to open files in the built-in editor"
                        .to_owned()
                } else {
                    format!("{path} is not in this pull request's diff")
                };
                self.show_toast(msg, true, cx);
            }
        }
    }

    /// Open a file link clicked in an Ask answer, pinned note, or AI Context
    /// message: when `builtin_only` (`⌥-click`) is true, open directly in
    /// Tempest's built-in editor even for files in the PR diff; otherwise jump
    /// to the PR diff if changed, or open in the configured editor.
    pub(super) fn open_chat_file(
        &mut self,
        path: &str,
        line: usize,
        builtin_only: bool,
        cx: &mut Context<Self>,
    ) {
        if !builtin_only {
            self.open_place(path, line, cx);
            return;
        }
        let opt_line = (line > 0).then_some(line);
        let resolved_path = if !path.contains('/')
            && self.file_index(path).is_none()
            && let Some(Ok(shown)) = &self.diff
        {
            let matches: Vec<String> = shown
                .files
                .iter()
                .filter(|f| f.path.rsplit('/').next() == Some(path))
                .map(|f| f.path.clone())
                .collect();
            if matches.len() == 1 { matches.into_iter().next().unwrap() } else { path.to_owned() }
        } else {
            path.to_owned()
        };
        self.open_outside_diff(&resolved_path, opt_line, true, cx);
    }

    /// A blast-radius hit or a cited place: in the diff if it is there,
    /// else in the editor.
    pub(super) fn open_place(&mut self, path: &str, line: usize, cx: &mut Context<Self>) {
        let line = (line > 0).then_some(line);
        if self.file_index(path).is_some() {
            self.jump_to_path_line(path, line, cx);
            return;
        }
        // Bare single-segment filename: if it uniquely matches a file in the PR diff,
        // jump directly to that diff file.
        if !path.contains('/')
            && let Some(Ok(shown)) = &self.diff
        {
            let matches: Vec<String> = shown
                .files
                .iter()
                .filter(|f| f.path.rsplit('/').next() == Some(path))
                .map(|f| f.path.clone())
                .collect();
            if matches.len() == 1 {
                self.jump_to_path_line(&matches[0], line, cx);
                return;
            }
        }
        self.open_outside_diff(path, line, false, cx);
    }

    /// Show the place asked for before the diff had loaded.
    pub(super) fn apply_pending_jump(&mut self, cx: &mut Context<Self>) {
        if let Some((path, line)) = self.workbench.pending_jump.take() {
            self.jump_to_path_line(&path, line, cx);
        }
    }

    pub(super) fn toggle_notes(&mut self, cx: &mut Context<Self>) {
        self.workbench.show_notes = !self.workbench.show_notes;
        self.record_diff_option("notes", if self.workbench.show_notes { "on" } else { "off" }, cx);
        self.workbench.notes_gen += 1;
        self.thread_cache = None;
        self.reset_diff_list();
        cx.notify();
    }

    fn rate_block(&mut self, block_kind: String, helpful: bool, cx: &mut Context<Self>) {
        if let Some(pr) = self.current_pr_slug() {
            self.record_telemetry(
                ReviewTelemetryEvent::BlockRated { pr, block_kind, helpful, ts_ms: now_ms() },
                cx,
            );
        }
        self.show_toast("Thanks: rating saved", false, cx);
    }

    /// Notes of the guide for one file, with their ids.
    pub(super) fn notes_for_file(&self, path: &str) -> Vec<PlacedNote> {
        let Some(guide) = self.workbench.loaded_guide() else {
            return Vec::new();
        };
        guide
            .chapters
            .iter()
            .flat_map(|chapter| {
                chapter
                    .notes
                    .iter()
                    .enumerate()
                    .filter(move |(_, note)| note.path == path)
                    .map(move |(i, note)| (format!("{}-{i}", chapter.id), note.clone()))
            })
            .collect()
    }

    /// Place the selected file's notes on rows of the active layout; the
    /// ones whose line is not shown go in slot 0.
    pub(super) fn place_notes(
        &self,
        selected: usize,
    ) -> (HashMap<usize, Vec<PlacedNote>>, Vec<PlacedNote>) {
        let mut by_row: HashMap<usize, Vec<PlacedNote>> = HashMap::new();
        let mut unplaced = Vec::new();
        if !self.workbench.show_notes || self.showing_orphaned {
            return (by_row, unplaced);
        }
        let Some(Ok(shown)) = &self.diff else {
            return (by_row, unplaced);
        };
        let Some(file) = shown.files.get(selected) else {
            return (by_row, unplaced);
        };
        let Some(prepared) = self.active_prepared(selected) else {
            return (by_row, unplaced);
        };
        let rows = self.active_rows(selected);
        for placed in self.notes_for_file(&file.path) {
            match note_row(&placed.1, rows, prepared, self.side_by_side) {
                Some(row) => by_row.entry(row).or_default().push(placed),
                None => unplaced.push(placed),
            }
        }
        (by_row, unplaced)
    }

    // --- Post-pass ---

    /// Hunks that changed since the reviewer last looked.
    pub(super) fn changed_hunk_hashes(&self) -> HashSet<String> {
        let (Some(state), head) = (&self.review_state, self.current_head_oid()) else {
            return HashSet::new();
        };
        self.digests
            .iter()
            .flat_map(|digest| digest.unit_hashes())
            .filter(|hash| state.is_unit_changed_since_last_look(&head, hash))
            .map(str::to_owned)
            .collect()
    }

    fn reveal_post_pass(&mut self, tab: PostPassTab, cx: &mut Context<Self>) {
        self.workbench.post_pass_tab = tab;
        if let Some(pr) = self.current_pr_slug() {
            let section = match tab {
                PostPassTab::Critique => "critique",
                PostPassTab::Quiz => "quiz",
            };
            self.record_telemetry(
                ReviewTelemetryEvent::PostPassRevealed {
                    pr,
                    section: section.to_owned(),
                    ts_ms: now_ms(),
                },
                cx,
            );
        }
        cx.notify();
    }

    pub(super) fn toggle_post_pass(&mut self, cx: &mut Context<Self>) {
        self.workbench.post_pass_open = !self.workbench.post_pass_open;
        if self.workbench.post_pass_open {
            let tab = self.workbench.post_pass_tab;
            self.reveal_post_pass(tab, cx);
        }
        cx.notify();
    }

    pub(super) fn answer_quiz(
        &mut self,
        question_id: String,
        option: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(guide) = self.workbench.loaded_guide().cloned() else {
            return;
        };
        self.workbench.quiz_progress.answers.entry(question_id).or_insert(option);
        let changed = self.changed_hunk_hashes();
        let visible = guide_ui::visible_questions(
            &guide.post_pass.quiz,
            &self.workbench.quiz_progress,
            &changed,
        );
        let score = guide_ui::quiz_score(&visible, &self.workbench.quiz_progress);
        if score.complete() && !self.workbench.quiz_progress.completed_logged {
            self.workbench.quiz_progress.completed_logged = true;
            if let Some(pr) = self.current_pr_slug() {
                self.record_telemetry(
                    ReviewTelemetryEvent::QuizCompleted {
                        pr,
                        correct: score.correct,
                        total: score.total,
                        ts_ms: now_ms(),
                    },
                    cx,
                );
            }
        }
        cx.notify();
    }

    // --- Ask ---

    /// Open the Ask drawer on one line of the file in front.
    pub(super) fn open_ask_for_line(
        &mut self,
        side: DiffSide,
        line: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let selected = shown.selected.min(shown.files.len().saturating_sub(1));
        let Some(file) = shown.files.get(selected) else {
            return;
        };
        let path = file.path.clone();
        let hunk_hash = raw_row_for_line(&file.rows, side, line).and_then(|row| {
            self.digests.get(selected).and_then(|digest| {
                digest
                    .hunks
                    .iter()
                    .find(|hunk| (hunk.start_row..hunk.end_row).contains(&row))
                    .map(|hunk| hunk.content_hash.clone())
            })
        });
        let snippet = self
            .active_rows(selected)
            .and_then(|rows| raw_row_for_line(rows, side, line).map(|at| snippet_around(rows, at)))
            .unwrap_or_default();
        let label = match side {
            DiffSide::Left => format!("{path}:{line} (old)"),
            DiffSide::Right => format!("{path}:{line}"),
        };
        let target = AskTarget {
            file_path: path,
            start_line: Some(line),
            end_line: None,
            hunk_hash,
            snippet,
            label,
        };
        self.open_ask(target, side, window, cx);
    }

    /// Open the Ask drawer on a chapter of the guide.
    pub(super) fn open_ask_for_chapter(
        &mut self,
        chapter_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(guide) = self.workbench.loaded_guide().cloned() else {
            return;
        };
        let Some(chapter) = guide.chapters.iter().find(|c| c.id == chapter_id) else {
            return;
        };
        let files: Vec<&str> = chapter.files.iter().map(|f| f.path.as_str()).collect();
        let target = AskTarget {
            file_path: files.first().map(|p| (*p).to_owned()).unwrap_or_default(),
            start_line: None,
            end_line: None,
            hunk_hash: None,
            snippet: format!(
                "Chapter: {}\n{}\nFiles: {}",
                chapter.title,
                chapter.summary,
                files.join(", ")
            ),
            label: chapter.title.clone(),
        };
        self.open_ask(target, DiffSide::Right, window, cx);
    }

    fn open_ask(
        &mut self,
        target: AskTarget,
        side: DiffSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workbench.ask_request += 1;
        self.workbench.ask_target = Some(target);
        self.workbench.ask_side = side;
        self.workbench.ask_status = AskStatus::Idle;
        self.workbench.ask_last_question.clear();
        self.ask_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn close_ask(&mut self, cx: &mut Context<Self>) {
        self.workbench.ask_request += 1;
        self.workbench.ask_target = None;
        self.workbench.ask_status = AskStatus::Idle;
        cx.notify();
    }

    /// Ask the question in the drawer's input, off the main thread.
    pub(super) fn submit_ask(&mut self, cx: &mut Context<Self>) {
        if matches!(self.workbench.ask_status, AskStatus::Thinking) {
            return;
        }
        let Some(target) = self.workbench.ask_target.clone() else {
            return;
        };
        let question = self.ask_input.read(cx).value().trim().to_owned();
        if question.is_empty() {
            return self.show_toast("Ask a question first.", true, cx);
        }
        let Some(Ok(detail)) = &self.detail else {
            return;
        };
        let mut detail = detail.clone();
        detail.head_ref_oid = self.current_head_oid();
        let request = AskRequest {
            detail,
            file_path: target.file_path.clone(),
            start_line: target.start_line,
            end_line: target.end_line,
            snippet: target.snippet.clone(),
            question: question.clone(),
        };
        let ask_path = target.file_path.clone();
        let ask_pr = self.current_pr_slug();
        if let Some(pr) = ask_pr.clone() {
            self.record_telemetry(
                ReviewTelemetryEvent::InlineAsk { pr, path: target.file_path, ts_ms: now_ms() },
                cx,
            );
        }
        self.workbench.ask_request += 1;
        let asked = self.workbench.ask_request;
        self.workbench.ask_last_question = question;
        self.workbench.ask_status = AskStatus::Thinking;
        let agent = self.workbench.agent();
        let ask_started = Instant::now();
        let (config, runner, cwd) =
            (self.config.clone(), self.agent_runner.clone(), self.agent_cwd());
        cx.spawn(async move |this, cx| {
            let answer = cx
                .background_executor()
                .spawn(async move {
                    let resolver = PathResolver::default();
                    let secrets = agent_secrets();
                    let context = AgentContext {
                        config: &config,
                        resolver: &resolver,
                        secrets: secrets.as_ref().map(|s| s as &dyn SecretStore),
                        runner: runner.as_ref(),
                    };
                    understanding::ask_about_selection(&context, agent, &cwd, &request)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.workbench.ask_request != asked {
                    return;
                }
                if let Some(pr) = ask_pr {
                    let (succeeded, citations, error_kind) = match &answer {
                        Ok(ans) => (true, ans.citations.len(), None),
                        Err(err) => (false, 0, Some(review_stats::classify_error(err))),
                    };
                    this.record_telemetry(
                        ReviewTelemetryEvent::InlineAskFinished {
                            pr,
                            path: ask_path,
                            agent: agent.display_name().to_owned(),
                            duration_ms: ask_started.elapsed().as_millis() as u64,
                            succeeded,
                            citations,
                            error_kind,
                            ts_ms: now_ms(),
                        },
                        cx,
                    );
                }
                this.workbench.ask_status = match answer {
                    Ok(answer) => AskStatus::Answered(answer),
                    Err(error) => AskStatus::Failed(error),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Keep an answer beside the code it is about.
    pub(super) fn pin_answer(
        &mut self,
        target: AskTarget,
        question: String,
        answer: String,
        cx: &mut Context<Self>,
    ) {
        let selected = self.selected.clone().unwrap_or_default();
        let state = self
            .review_state
            .get_or_insert_with(|| PrReviewState::new(&selected.0, &selected.1, selected.2));
        state.add_pinned_note(
            &target.file_path,
            target.start_line,
            target.hunk_hash,
            &question,
            &answer,
            now_ms(),
        );
        self.persist_review_state(cx);
        if let Some(pr) = self.current_pr_slug() {
            self.record_telemetry(
                ReviewTelemetryEvent::AskAction {
                    pr,
                    action: "pinned".to_owned(),
                    ts_ms: now_ms(),
                },
                cx,
            );
        }
        self.show_toast("Pinned to hunk", false, cx);
    }

    pub(super) fn unpin_note(&mut self, id: String, cx: &mut Context<Self>) {
        if let Some(state) = &mut self.review_state
            && state.remove_pinned_note(&id, now_ms())
        {
            self.persist_review_state(cx);
        }
        cx.notify();
    }

    /// Start a review comment on the asked-about line with the answer in
    /// it, unsent, so the reviewer edits and posts it themselves.
    pub(super) fn draft_comment(
        &mut self,
        target: AskTarget,
        body: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(line) = target.start_line else {
            return self.show_toast("Pick a line to comment on.", true, cx);
        };
        let side = self.workbench.ask_side;
        self.open_comment_draft(&target.file_path, side, line, body, window, cx);
        if let Some(pr) = self.current_pr_slug() {
            self.record_telemetry(
                ReviewTelemetryEvent::AskAction {
                    pr,
                    action: "drafted_comment".to_owned(),
                    ts_ms: now_ms(),
                },
                cx,
            );
        }
    }

    /// Open the inline comment box on a line of the diff with `body` in it.
    ///
    /// What the reviewer has typed in the box is never thrown away: on the
    /// same line, `body` is added after it; on another line (or a reply),
    /// nothing is opened and the reviewer is asked to finish that first.
    fn open_comment_draft(
        &mut self,
        path: &str,
        side: DiffSide,
        line: usize,
        body: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.file_index(path) else {
            return;
        };
        let commit_id = match &self.diff {
            Some(Ok(shown)) => shown.head_oid.clone(),
            _ => return,
        };
        let composer =
            InlineComposer::NewLine { path: path.to_owned(), side, line: line as u64, commit_id };
        let typed = match &self.composer {
            Some(_) => self.inline_comment.read(cx).value().trim().to_owned(),
            None => String::new(),
        };
        let text = if typed.is_empty() || typed == body.trim() {
            Some(body)
        } else if self.composer.as_ref() != Some(&composer) {
            return self.show_toast(
                "Add or cancel the comment you are writing before starting another.",
                true,
                cx,
            );
        } else if typed.contains(body.trim()) {
            None
        } else {
            Some(format!("{typed}\n\n{}", body.trim()))
        };
        if self.page != Page::Changes {
            self.show_page(Page::Changes, cx);
        }
        // An inline comment lives on a diff row, so leave Rendered mode if active for this file.
        if self.rendered_preview && self.is_file_rendered_at(index) {
            self.rendered_preview = false;
            self.clear_html_surfaces();
        }
        // Scrolled to once the file is ready, if it is still being prepared.
        self.pending_scroll_line = Some((index, line, Some(side)));
        if !matches!(&self.diff, Some(Ok(shown)) if shown.selected == index)
            || self.showing_orphaned
        {
            self.select_diff_file(index, cx);
        }
        self.ensure_thread_cache();
        let item = self.item_for_line_anchor(side, line).unwrap_or(0);
        if self.composer.as_ref() != Some(&composer) {
            self.open_composer(composer, item, window, cx);
        }
        self.inline_comment.update(cx, |input, cx| {
            if let Some(text) = text {
                input.set_value(text, window, cx);
            }
            input.focus(window, cx);
        });
        if let Some(item) = self.resolve_composer_item() {
            self.composer_item = Some(item);
            self.pending_scroll_line = None;
            self.diff_list
                .scroll_to(gpui_kit::ListOffset { item_ix: item, offset_in_item: px(0.) });
        }
        cx.notify();
    }

    // --- Critique ---

    /// Leave a critique finding on the pull request: in a comment on its
    /// line, opened for the reviewer to edit and add to the review, or,
    /// when that line cannot be commented on, in the review's summary.
    ///
    /// Before the diff is there, the Changes page is shown and the finding
    /// is added once the diff has loaded.
    pub(super) fn add_critique_to_review(
        &mut self,
        finding: CritiqueFinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.pr_is_open() {
            return self.show_toast(
                "Comments can be left only while the pull request is open.",
                true,
                cx,
            );
        }
        // Built at an older head, the finding's line number is that
        // commit's: on the diff shown it could be any other line.
        let current_head = self.current_head_oid();
        if let Some(guide) = self.workbench.loaded_guide()
            && guide_ui::is_stale(guide, &current_head)
        {
            let old = guide.head_oid.clone();
            return self.add_critique_to_summary(
                &finding,
                SummaryReason::OlderCommit(old),
                window,
                cx,
            );
        }
        if !matches!(self.diff, Some(Ok(_))) {
            self.pending_critique = Some(finding);
            // Shown, the Changes page loads the diff (unless already loading).
            if self.page != Page::Changes || matches!(self.diff, Some(Err(_))) {
                self.show_page(Page::Changes, cx);
            }
            return cx.notify();
        }
        if !self.can_comment_on_pr() {
            return self.show_toast(
                "The diff shown is not of the pull request's latest commit. Reload it and try again.",
                true,
                cx,
            );
        }
        let target = if finding.path.trim().is_empty() {
            Err(SummaryReason::NoFile)
        } else if finding.line == 0 {
            Err(SummaryReason::NoLine)
        } else {
            match &self.diff {
                Some(Ok(shown)) => shown
                    .files
                    .iter()
                    .find(|file| file.path == finding.path)
                    .ok_or(SummaryReason::FileNotInDiff)
                    .and_then(|file| {
                        review::critique_comment_line(file, finding.line)
                            .ok_or(SummaryReason::LineNotInDiff)
                    }),
                _ => Err(SummaryReason::LineNotInDiff),
            }
        };
        match target {
            Ok((side, line)) => {
                let path = finding.path.clone();
                if let Some(pr) = self.current_pr_slug() {
                    self.record_telemetry(
                        ReviewTelemetryEvent::CritiqueAddedToReview {
                            pr,
                            severity: finding.severity.as_str().to_owned(),
                            grounded: finding.grounded,
                            destination: "inline".to_owned(),
                            ts_ms: now_ms(),
                        },
                        cx,
                    );
                }
                self.open_comment_draft(
                    &path,
                    side,
                    line as usize,
                    finding.comment_body(),
                    window,
                    cx,
                )
            }
            Err(why) => self.add_critique_to_summary(&finding, why, window, cx),
        }
    }

    /// Add a critique finding to the end of the review's summary, with
    /// where it points, unless the summary has it already.
    fn add_critique_to_summary(
        &mut self,
        finding: &CritiqueFinding,
        why: SummaryReason,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let finding_body = finding.comment_body();
        let summary = self.comment.read(cx).value().trim_end().to_string();
        let already = !finding_body.trim().is_empty() && summary.contains(finding_body.trim());
        if !already {
            if let Some(pr) = self.current_pr_slug() {
                self.record_telemetry(
                    ReviewTelemetryEvent::CritiqueAddedToReview {
                        pr,
                        severity: finding.severity.as_str().to_owned(),
                        grounded: finding.grounded,
                        destination: "summary".to_owned(),
                        ts_ms: now_ms(),
                    },
                    cx,
                );
            }
            let place = finding.place();
            let note = match (&why, place) {
                (SummaryReason::OlderCommit(head), Some(place)) => {
                    format!("(`{place}`, in older commit {})", short_oid(head))
                }
                (SummaryReason::OlderCommit(head), None) => {
                    format!("(in older commit {})", short_oid(head))
                }
                (_, Some(place)) => format!("(`{place}`)"),
                (_, None) => String::new(),
            };
            let body =
                if note.is_empty() { finding_body } else { format!("{finding_body}\n\n{note}") };
            let text = if summary.is_empty() { body } else { format!("{summary}\n\n{body}") };
            self.comment.update(cx, |input, cx| input.set_value(text, window, cx));
        }
        self.comment.update(cx, |input, cx| input.focus(window, cx));
        self.review_bar_open = true;
        self.feedback_open = false;
        let toast = if already {
            "That finding is already in the review's summary.".to_owned()
        } else {
            let reason = match why {
                SummaryReason::OlderCommit(_) => {
                    "The critique was written for an older commit".to_owned()
                }
                SummaryReason::NoFile => "The finding names no file".to_owned(),
                SummaryReason::NoLine => "The finding names no line".to_owned(),
                SummaryReason::FileNotInDiff => {
                    format!("{} is not in the diff", finding.path.trim())
                }
                SummaryReason::LineNotInDiff => "That line is not in the diff".to_owned(),
            };
            format!("{reason}, so the finding was added to the review's summary.")
        };
        self.show_toast(toast, false, cx);
    }

    /// Why "Address in New Session" is disabled, or `None` when the pull
    /// request is checked out locally and not known to be behind its head.
    pub(super) fn address_critique_disabled_reason(
        &self,
    ) -> Option<guide_ui::AddressDisabledReason> {
        let local = match &self.detail {
            Some(Ok(detail)) => detail.local.as_ref(),
            _ => None,
        };
        match local.and_then(|local| local.worktree_path.as_ref().map(|_| local.up_to_date)) {
            None => Some(guide_ui::AddressDisabledReason::NotCheckedOut),
            Some(Some(false)) => Some(guide_ui::AddressDisabledReason::CheckoutBehind),
            Some(Some(true) | None) => None,
        }
    }

    /// Start a new agent session in the pull request's worktree, with the
    /// guide's agent, to check a critique finding and fix it.
    pub(super) fn address_critique(&mut self, finding: CritiqueFinding, cx: &mut Context<Self>) {
        let (Some(worktree), Some(Ok(detail))) = (self.local_worktree_path(), &self.detail) else {
            return self.show_toast("Check out the pull request first.", true, cx);
        };
        if detail.local.as_ref().and_then(|local| local.up_to_date) == Some(false) {
            return self.show_toast(
                "Update this checkout to the pull request's latest commit first.",
                true,
                cx,
            );
        }
        let stale_guide = self
            .workbench
            .loaded_guide()
            .is_some_and(|guide| guide_ui::is_stale(guide, &self.current_head_oid()));
        let prompt = review::critique_fix_prompt(detail, &finding, stale_guide);
        let kind = match self.workbench.agent() {
            ReviewAgentKind::Claude => PaneTabKind::Claude,
            ReviewAgentKind::Codex => PaneTabKind::Codex,
            ReviewAgentKind::Antigravity => PaneTabKind::Antigravity,
        };
        cx.emit(PrReviewEvent::AskAgent {
            worktree,
            kind,
            label: format!("PR #{} fix", detail.number),
            pr: review_sessions::pr_key(&detail.owner, &detail.repo, detail.number),
            follow_up: String::new(),
            prompt,
            fresh: true,
            link_session: false,
        });
    }

    // --- Blast radius ---

    /// Work out, with one `git grep`, what the changed symbols are used by.
    pub(super) fn load_blast_radius(&mut self, cx: &mut Context<Self>) {
        let Some(repo_path) =
            self.local_worktree_path().map(PathBuf::from).or_else(|| self.local_repo_path())
        else {
            return;
        };
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        self.workbench.blast_request += 1;
        self.workbench.blast_radius_loading = true;
        let request = self.workbench.blast_request;
        let head_oid = shown.head_oid.clone();
        let scan_head = head_oid.clone();
        let wanted = self.selected.clone();
        let tools = self.tools.clone();
        let files: Vec<DiffFile> = shown.files.iter().map(|f| (**f).clone()).collect();
        let signals = self.signals.clone();
        cx.spawn(async move |this, cx| {
            let radius = cx
                .background_executor()
                .spawn(async move {
                    blast_radius::compute_text_blast_radius_at_commit(
                        &tools, &repo_path, &scan_head, &files, &signals,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.workbench.blast_request != request || this.selected != wanted {
                    return;
                }
                this.workbench.blast_radius_loading = false;
                this.workbench.blast_radius = Some(radius);
                this.workbench.blast_radius_head = Some(head_oid);
                this.workbench.lsp_blast_loaded.clear();
                this.workbench.lsp_blast_loading = None;
                this.upgrade_blast_with_lsp(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn toggle_blast(&mut self, cx: &mut Context<Self>) {
        self.workbench.blast_expanded = !self.workbench.blast_expanded;
        self.record_diff_option(
            "blast_radius",
            if self.workbench.blast_expanded { "on" } else { "off" },
            cx,
        );
        self.upgrade_blast_with_lsp(cx);
        cx.notify();
    }

    /// With the strip open, ask the file's language server for exact uses
    /// of its changed symbols, once per file.
    pub(super) fn upgrade_blast_with_lsp(&mut self, cx: &mut Context<Self>) {
        if !self.workbench.blast_expanded || self.workbench.lsp_blast_loading.is_some() {
            return;
        }
        let (Some(registry), Some(worktree)) = (self.lsp.clone(), self.local_worktree_path())
        else {
            return;
        };
        let Some(Ok(shown)) = &self.diff else {
            return;
        };
        let selected = shown.selected;
        if self.workbench.lsp_blast_loaded.contains(&selected) {
            return;
        }
        let Some(file) = shown.files.get(selected) else {
            return;
        };
        let path = file.path.clone();
        let Some(symbols) = self
            .workbench
            .blast_radius
            .as_ref()
            .and_then(|radius| radius.by_file.get(&path))
            .map(|file| file.changed_symbols.clone())
            .filter(|symbols| !symbols.is_empty())
        else {
            self.workbench.lsp_blast_loaded.insert(selected);
            return;
        };
        let diff_paths: HashSet<String> = shown.files.iter().map(|f| f.path.clone()).collect();
        self.workbench.lsp_blast_loading = Some(selected);
        let request = self.workbench.blast_request;
        cx.spawn(async move |this, cx| {
            let lookup_paths = diff_paths.clone();
            let lookup_path = path.clone();
            let hits = cx
                .background_executor()
                .spawn(async move {
                    panels::query_lsp_blast_radius_for_file(
                        &registry,
                        &worktree,
                        &lookup_path,
                        &symbols,
                        &lookup_paths,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.workbench.blast_request != request {
                    return;
                }
                this.workbench.lsp_blast_loading = None;
                this.workbench.lsp_blast_loaded.insert(selected);
                if let Some(radius) = &mut this.workbench.blast_radius {
                    for (symbol, hits) in hits {
                        blast_radius::merge_lsp_hits(radius, &path, &symbol, hits, &diff_paths);
                    }
                }
                // The file in front may have changed while the server was asked.
                this.upgrade_blast_with_lsp(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // --- Rendering ---

    /// The agent pill, Build Guide and Finish Pass, for the PR header.
    /// The guide's controls at the right of the page tabs: build it (the
    /// split button's menu picks which agent writes it), and once there is
    /// one, the pass that checks what was understood.
    pub(super) fn render_guide_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        use gpui_kit::assets::IconName;
        use gpui_kit::component::button::{Button, ButtonVariants as _, DropdownButton};
        use gpui_kit::component::menu::PopupMenuItem;
        use gpui_kit::component::{Selectable as _, Sizable as _};

        let wb = &self.workbench;
        let active_build = self.active_guide_build();
        let building = active_build.is_some();
        let post_pass_building = active_build.as_ref().is_some_and(|b| b.post_pass_building);
        let agent = wb.agent();
        let display_agent = active_build.as_ref().map(|build| build.agent).unwrap_or(agent);
        let build_label = if building {
            "Building Guide…"
        } else if wb.loaded_guide().is_some() {
            "Rebuild Guide"
        } else {
            "Build Guide"
        };
        let build_tooltip = if building {
            format!(
                "{} is building the reading guide in the background — you can review other pull requests meanwhile",
                display_agent.display_name()
            )
        } else {
            format!("Have {} read the pull request and write a reading guide", agent.display_name())
        };
        let choices = wb.agent_choices();
        let view = cx.weak_entity();
        let build = DropdownButton::new("review-guide-actions")
            .small()
            .ghost()
            .button(
                Button::new("review-build-guide")
                    .icon(IconName::Sparkles)
                    .label(format!("{build_label} · {}", display_agent.display_name()))
                    .loading(building)
                    .tooltip(build_tooltip)
                    .debug_selector(|| "review-build-guide".to_owned())
                    .on_click(cx.listener(|this, _, _, cx| this.build_guide(cx))),
            )
            .menu_accessibility_label("Choose the agent that builds the guide")
            .dropdown_menu(move |mut menu, _, _| {
                menu = menu.label("Build the guide with");
                for choice in &choices {
                    let (choice, view) = (*choice, view.clone());
                    menu = menu.item(
                        PopupMenuItem::new(choice.display_name())
                            .checked(choice == agent)
                            .on_click(move |_, _, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.workbench.guide_agent = Some(choice);
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu
            });
        div()
            .flex()
            .items_center()
            .gap_1()
            .child(build)
            .when(wb.loaded_guide().is_some(), |row| {
                let tooltip = if post_pass_building {
                    "Preparing post-pass critique and comprehension quiz…"
                } else {
                    "Verify and critique: check what you understood before you submit"
                };
                row.child(
                    super::chrome::tool_button(
                        "review-finish-pass",
                        IconName::CircleCheck,
                        Some("Finish Pass"),
                        tooltip,
                    )
                    .loading(post_pass_building)
                    .selected(wb.post_pass_open)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_post_pass(cx))),
                )
            })
            .into_any_element()
    }

    /// Transient build progress or failure card shown on the Overview page
    /// before a guide exists (once a guide exists, the Guide tab takes over).
    pub(super) fn render_guide_status_for_overview(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.has_guide_page() {
            return None;
        }
        let active_build = self.active_guide_build();
        match &self.workbench.guide {
            Some(Ok(_)) if active_build.as_ref().is_some_and(|b| b.brief_building) => {
                let build = active_build.as_ref().unwrap();
                // Chapters finished before Brief on a fresh build: show live
                // status instead of rendering a fabricated default orientation.
                Some(
                    div()
                        .id("review-guide-building-status")
                        .debug_selector(|| "review-guide-building-status".to_owned())
                        .rounded_md()
                        .border_1()
                        .border_color(theme::blue().opacity(0.35))
                        .bg(theme::blue().opacity(0.08))
                        .p_3()
                        .text_size(px(12.))
                        .text_color(theme::subtext1())
                        .child(build.progress.clone().unwrap_or_else(|| {
                            format!(
                                "{} is building the orientation brief…",
                                build.agent.display_name()
                            )
                        }))
                        .into_any_element(),
                )
            }
            Some(Err(error)) => Some(
                div()
                    .id("review-guide-error")
                    .debug_selector(|| "review-guide-error".to_owned())
                    .rounded_md()
                    .border_1()
                    .border_color(theme::red())
                    .bg(theme::mantle())
                    .p_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(12.))
                    .child(
                        div()
                            .flex_1()
                            .text_color(theme::red())
                            .child(format!("The guide could not be built: {error}")),
                    )
                    .child(
                        button("review-guide-retry", "Retry")
                            .debug_selector(|| "review-guide-retry".to_owned())
                            .on_click(cx.listener(|this, _, _, cx| this.build_guide(cx))),
                    )
                    .into_any_element(),
            ),
            None if let Some(build) = active_build => Some(
                div()
                    .id("review-guide-building")
                    .debug_selector(|| "review-guide-building".to_owned())
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface0())
                    .bg(theme::mantle())
                    .p_3()
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child(build.progress.unwrap_or_else(|| {
                        format!(
                            "{} is reading the pull request and building a guide…",
                            build.agent.display_name()
                        )
                    }))
                    .into_any_element(),
            ),
            _ => None,
        }
    }

    /// The generated orientation brief (plus live status when rebuilding or
    /// finishing remaining passes) for the Guide tab.
    pub(super) fn render_guide_page_content(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.has_guide_page() {
            return None;
        }
        let guide = self.workbench.loaded_guide()?;
        let active_build = self.active_guide_build();
        let view = cx.weak_entity();
        let callbacks = BriefCallbacks {
            on_set_depth: Rc::new({
                let view = view.clone();
                move |depth, _, cx: &mut App| {
                    let _ = view.update(cx, |this, cx| {
                        this.workbench.brief_depth = depth;
                        cx.notify();
                    });
                }
            }),
            on_jump_file: self.jump_callback(),
            on_update_interdiff: Rc::new({
                let view = view.clone();
                move |_, cx: &mut App| {
                    let _ = view.update(cx, |this, cx| this.update_guide_interdiff(cx));
                }
            }),
            on_rebuild: Rc::new({
                let view = view.clone();
                move |_, cx: &mut App| {
                    let _ = view.update(cx, |this, cx| this.build_guide(cx));
                }
            }),
            on_rate: Rc::new({
                let view = view.clone();
                move |kind, helpful, _, cx: &mut App| {
                    let _ = view.update(cx, |this, cx| this.rate_block(kind, helpful, cx));
                }
            }),
            on_toggle_diagram_expand: Rc::new({
                let view = view.clone();
                move |_, cx: &mut App| {
                    let _ = view.update(cx, |this, cx| {
                        this.workbench.diagram_expanded = !this.workbench.diagram_expanded;
                        cx.notify();
                    });
                }
            }),
            on_set_diagram_zoom: Rc::new({
                let view = view.clone();
                move |zoom, _, cx: &mut App| {
                    let _ = view.update(cx, |this, cx| {
                        this.workbench.diagram_zoom = zoom;
                        cx.notify();
                    });
                }
            }),
            on_open_diagram: Rc::new(move |title, diagram, _, cx: &mut App| {
                let _ =
                    view.update(cx, |_, cx| cx.emit(PrReviewEvent::OpenMermaid { title, diagram }));
            }),
        };
        let mostly_familiar = self.familiarity.as_ref().is_some_and(|fam| {
            !fam.by_path.is_empty() && fam.unfamiliar_count * 2 < fam.by_path.len()
        });
        let brief = guide_ui::render_orientation_brief(
            guide,
            &self.current_head_oid(),
            self.workbench.brief_depth,
            mostly_familiar,
            DiagramViewState {
                render: &self.workbench.diagram_render,
                expanded: self.workbench.diagram_expanded,
                zoom: self.workbench.diagram_zoom,
                scroll: &self.workbench.diagram_scroll,
            },
            &callbacks,
        );
        if let Some(status) = active_build.as_ref().and_then(|b| b.progress.as_deref()) {
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .id("review-guide-building-status")
                            .debug_selector(|| "review-guide-building-status".to_owned())
                            .rounded_md()
                            .border_1()
                            .border_color(theme::blue().opacity(0.35))
                            .bg(theme::blue().opacity(0.08))
                            .px_3()
                            .py_1p5()
                            .text_size(px(11.5))
                            .text_color(theme::subtext1())
                            .child(status.to_owned()),
                    )
                    .child(brief)
                    .into_any_element(),
            )
        } else {
            Some(brief)
        }
    }

    pub(super) fn jump_callback(&self) -> guide_ui::JumpFile {
        let view = self.weak_self.clone();
        Rc::new(move |path, line, _, cx: &mut App| {
            let _ = view.update(cx, |this, cx| this.jump_to_path_line(&path, line, cx));
        })
    }

    pub(super) fn note_callbacks(&self) -> NoteCallbacks {
        let view = self.weak_self.clone();
        NoteCallbacks {
            on_rate: Rc::new(move |id, helpful, _, cx: &mut App| {
                let _ =
                    view.update(cx, |this, cx| this.rate_block(format!("note:{id}"), helpful, cx));
            }),
        }
    }

    /// Guided / All Files pills, and the five-minute filter when guided.
    pub(super) fn render_sidebar_mode(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let guide = self.workbench.loaded_guide()?;
        if guide.chapters.is_empty() {
            return None;
        }
        let guided = self.workbench.sidebar_mode == SidebarMode::Guided;
        let pill = super::chrome::seg_pill;
        Some(
            div()
                .flex()
                .items_center()
                .gap_0p5()
                .child(pill("review-sidebar-guided", "Guided", guided).on_click(cx.listener(
                    |this, _, _, cx| {
                        let changed = this.workbench.sidebar_mode != SidebarMode::Guided;
                        this.workbench.sidebar_mode = SidebarMode::Guided;
                        this.workbench.sidebar_settled = true;
                        if changed && let Some(pr) = this.current_pr_slug() {
                            this.record_telemetry(
                                ReviewTelemetryEvent::SidebarModeChanged {
                                    pr,
                                    mode: "guided".to_owned(),
                                    had_guide: this.workbench.loaded_guide().is_some(),
                                    ts_ms: now_ms(),
                                },
                                cx,
                            );
                        }
                        this.open_first_chapter_file(cx);
                    },
                )))
                .child(pill("review-sidebar-all", "All Files", !guided).on_click(cx.listener(
                    |this, _, _, cx| {
                        let changed = this.workbench.sidebar_mode != SidebarMode::AllFiles;
                        this.workbench.sidebar_mode = SidebarMode::AllFiles;
                        this.workbench.sidebar_settled = true;
                        if changed && let Some(pr) = this.current_pr_slug() {
                            this.record_telemetry(
                                ReviewTelemetryEvent::SidebarModeChanged {
                                    pr,
                                    mode: "all_files".to_owned(),
                                    had_guide: this.workbench.loaded_guide().is_some(),
                                    ts_ms: now_ms(),
                                },
                                cx,
                            );
                        }
                        cx.notify();
                    },
                )))
                .when(guided, |row| {
                    row.child(div().flex_1()).child(
                        pill("review-critical-path", "5 min", self.workbench.critical_path_only)
                            .tooltip(|window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(
                                    "Only the chapters on the critical path: a five-minute read",
                                )
                                .build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.workbench.critical_path_only =
                                    !this.workbench.critical_path_only;
                                cx.notify();
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    /// A chapter's row in the guided sidebar.
    pub(super) fn render_chapter_row(
        &self,
        ci: usize,
        chapter: &GuideChapter,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.workbench.selected_chapter.as_deref() == Some(chapter.id.as_str());
        let id = chapter.id.clone();
        let selector = format!("review-chapter-{ci}");
        div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector)
            .mx_1()
            .mt_1()
            .px_2()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .flex()
            .flex_col()
            .gap_0p5()
            .when(active, |row| row.bg(theme::surface0()))
            .hover(|style| style.bg(theme::surface0()))
            .on_click(cx.listener(move |this, _, _, cx| this.select_chapter(id.clone(), cx)))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(if active { theme::text() } else { theme::subtext1() })
                    .child(format!("{}. {}", ci + 1, chapter.title)),
            )
            .child(guide_ui::render_chapter_badges(chapter))
            .into_any_element()
    }

    /// The chapter header, pinned answers and blast-radius strip above
    /// the diff list.
    pub(super) fn render_above_diff(&self, file_path: &str) -> Vec<AnyElement> {
        let mut above = Vec::new();
        let view = self.weak_self.clone();
        if self.workbench.guided()
            && let Some(guide) = self.workbench.loaded_guide()
            && let Some(chapter) = self
                .workbench
                .selected_chapter
                .as_ref()
                .and_then(|id| guide.chapters.iter().find(|c| &c.id == id))
        {
            let toggle_view = view.clone();
            let ask_view = view.clone();
            let chapter_id = chapter.id.clone();
            above.push(
                div()
                    .id("review-chapter-header")
                    .flex_none()
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .child(guide_ui::render_chapter_header(
                        chapter,
                        self.workbench.show_traced_example,
                        Rc::new(move |_, cx: &mut App| {
                            let _ = toggle_view.update(cx, |this, cx| {
                                this.workbench.show_traced_example =
                                    !this.workbench.show_traced_example;
                                cx.notify();
                            });
                        }),
                        self.jump_callback(),
                        Rc::new(move |window, cx: &mut App| {
                            let _ = ask_view.update(cx, |this, cx| {
                                this.open_ask_for_chapter(&chapter_id, window, cx)
                            });
                        }),
                    ))
                    .into_any_element(),
            );
        }

        if let Some(state) = &self.review_state {
            let notes = state.pinned_notes_for_file(file_path);
            let unpin_view = view.clone();
            let jump_view = view.clone();
            let place_view = view.clone();
            if let Some(strip) = panels::render_pinned_notes(
                &notes,
                Rc::new(move |id, _, cx: &mut App| {
                    let _ = unpin_view.update(cx, |this, cx| this.unpin_note(id, cx));
                }),
                Rc::new(move |line, _, cx: &mut App| {
                    let _ = jump_view.update(cx, |this, cx| {
                        if let Some(Ok(shown)) = &this.diff {
                            let selected = shown.selected;
                            this.jump_to_file_line(selected, Some(line), cx);
                        }
                    });
                }),
                Arc::new(move |path, line, builtin_only, _, cx: &mut App| {
                    let _ = place_view
                        .update(cx, |this, cx| this.open_chat_file(&path, line, builtin_only, cx));
                }),
            ) {
                above.push(
                    div()
                        .id("review-pinned-notes")
                        .debug_selector(|| "review-pinned-notes".to_owned())
                        .flex_none()
                        .max_h(px(200.))
                        .overflow_y_scroll()
                        .px_3()
                        .py_1()
                        .border_b_1()
                        .border_color(theme::surface0())
                        .child(strip)
                        .into_any_element(),
                );
            }
        }

        let radius = self.workbench.blast_radius.as_ref();
        let toggle_view = view.clone();
        let open_view = view;
        let selected = match &self.diff {
            Some(Ok(shown)) => shown.selected,
            _ => 0,
        };
        if let Some(strip) = panels::render_blast_radius_strip(
            radius.and_then(|radius| radius.by_file.get(file_path)),
            radius,
            self.workbench.blast_expanded,
            self.workbench.lsp_blast_loading == Some(selected),
            self.local_repo_path().is_some(),
            &BlastCallbacks {
                on_toggle: Rc::new(move |_, cx: &mut App| {
                    let _ = toggle_view.update(cx, |this, cx| this.toggle_blast(cx));
                }),
                on_open_hit: Arc::new(move |path, line, _, cx: &mut App| {
                    let _ = open_view.update(cx, |this, cx| this.open_place(&path, line, cx));
                }),
            },
        ) {
            above.push(
                div()
                    .flex_none()
                    .border_b_1()
                    .border_color(theme::surface0())
                    .child(strip)
                    .into_any_element(),
            );
        }
        above
    }

    /// The Ask drawer, below the diff, while something is asked about.
    pub(super) fn render_ask_below_diff(&self, can_comment: bool) -> Option<AnyElement> {
        let target = self.workbench.ask_target.as_ref()?;
        let view = self.weak_self.clone();
        let (submit, close, cite, chat_link, pin, draft) =
            (view.clone(), view.clone(), view.clone(), view.clone(), view.clone(), view);
        let callbacks = AskCallbacks {
            on_submit: Rc::new(move |_, cx: &mut App| {
                let _ = submit.update(cx, |this, cx| this.submit_ask(cx));
            }),
            on_close: Rc::new(move |_, cx: &mut App| {
                let _ = close.update(cx, |this, cx| this.close_ask(cx));
            }),
            on_jump_citation: Arc::new(move |path, line, _, cx: &mut App| {
                let _ = cite.update(cx, |this, cx| this.open_place(&path, line, cx));
            }),
            on_open_chat_file: Arc::new(move |path, line, builtin_only, _, cx: &mut App| {
                let _ = chat_link
                    .update(cx, |this, cx| this.open_chat_file(&path, line, builtin_only, cx));
            }),
            on_pin_answer: Rc::new(move |target, question, answer, _, cx: &mut App| {
                let _ = pin.update(cx, |this, cx| this.pin_answer(target, question, answer, cx));
            }),
            on_draft_comment: Rc::new(move |target, body, window, cx: &mut App| {
                let _ = draft.update(cx, |this, cx| this.draft_comment(target, body, window, cx));
            }),
        };
        Some(
            div()
                .id("review-ask-drawer")
                .debug_selector(|| "review-ask-drawer".to_owned())
                .flex_none()
                .max_h(px(420.))
                .overflow_y_scroll()
                .p_2()
                .border_t_1()
                .border_color(theme::surface0())
                .child(panels::render_ask_drawer(
                    target,
                    &self.ask_input,
                    &self.workbench.ask_last_question,
                    &self.workbench.ask_status,
                    can_comment,
                    &callbacks,
                ))
                .into_any_element(),
        )
    }

    /// The critique and quiz, beside the diff, once the reviewer opens them.
    pub(super) fn render_post_pass_panel(&self) -> Option<AnyElement> {
        if !self.workbench.post_pass_open {
            return None;
        }
        let guide = self.workbench.loaded_guide()?;
        let view = self.weak_self.clone();
        let (tab_view, answer_view, interdiff_view, close_view) =
            (view.clone(), view.clone(), view.clone(), view);
        let address_disabled = self.address_critique_disabled_reason();
        let callbacks = PostPassCallbacks {
            on_select_tab: Rc::new(move |tab, _, cx: &mut App| {
                let _ = tab_view.update(cx, |this, cx| this.reveal_post_pass(tab, cx));
            }),
            on_jump_file: self.jump_callback(),
            on_answer_quiz: Rc::new(move |id, option, _, cx: &mut App| {
                let _ = answer_view.update(cx, |this, cx| this.answer_quiz(id, option, cx));
            }),
            on_toggle_interdiff_quiz: Rc::new(move |_, cx: &mut App| {
                let _ = interdiff_view.update(cx, |this, cx| {
                    this.workbench.quiz_progress.interdiff_only =
                        !this.workbench.quiz_progress.interdiff_only;
                    cx.notify();
                });
            }),
            on_close: Rc::new(move |_, cx: &mut App| {
                let _ = close_view.update(cx, |this, cx| {
                    this.workbench.post_pass_open = false;
                    cx.notify();
                });
            }),
            on_add_to_review: self.pr_is_open().then(|| {
                let view = self.weak_self.clone();
                Rc::new(move |finding, window: &mut Window, cx: &mut App| {
                    let _ = view
                        .update(cx, |this, cx| this.add_critique_to_review(finding, window, cx));
                }) as guide_ui::CritiqueAction
            }),
            on_address: address_disabled.is_none().then(|| {
                let view = self.weak_self.clone();
                Rc::new(move |finding, _: &mut Window, cx: &mut App| {
                    let _ = view.update(cx, |this, cx| this.address_critique(finding, cx));
                }) as guide_ui::CritiqueAction
            }),
            address_disabled,
            address_agent: self.workbench.agent().display_name().into(),
        };
        Some(
            div()
                .w(px(420.))
                .flex_none()
                .h_full()
                .min_h_0()
                .border_l_1()
                .border_color(theme::surface0())
                .bg(theme::base())
                .overflow_hidden()
                .child(guide_ui::render_post_pass_drawer(
                    guide,
                    self.workbench.post_pass_tab,
                    &self.workbench.quiz_progress,
                    &self.changed_hunk_hashes(),
                    self.active_guide_build().is_some_and(|b| b.post_pass_building),
                    &callbacks,
                ))
                .into_any_element(),
        )
    }
}

/// Why a critique finding goes to the review's summary rather than onto a
/// line of the diff.
enum SummaryReason {
    /// The critique was written for this older head commit.
    OlderCommit(String),
    NoFile,
    NoLine,
    FileNotInDiff,
    LineNotInDiff,
}

/// A commit's id as it is usually shown: its first seven characters.
fn short_oid(oid: &str) -> &str {
    oid.get(..7).unwrap_or(oid)
}

/// Write a diagram's page to the data folder, readable only by this user (it
/// can describe a private repository), and return its address.
pub fn write_mermaid_page(paths: &Paths, title: &str, diagram: &str) -> Result<String, String> {
    let html = tempest_core::markdown::build_mermaid_html(diagram, title);
    let dir = paths.mermaid_diagrams_dir();
    let dir_name = dir.file_name().and_then(|name| name.to_str()).unwrap_or("mermaid-diagrams");
    let path = tempest_core::config::write_atomic_private_under(
        paths.root(),
        &[dir_name],
        &format!("review-{}.html", uuid::Uuid::new_v4()),
        html.as_bytes(),
    )
    .map_err(|e| format!("Could not write the diagram: {e}"))?;
    Ok(tempest_core::url_utils::file_url(&path.to_string_lossy()))
}

#[cfg(test)]
mod tests;
