//! GPUI components for PR Orientation Brief, Guided Chapters, Anchored Notes, and Post-Pass Verification.
//!
//! Each piece is a plain function of a verified [`ReviewGuideV1`] (or a part
//! of one), some view state, and callbacks. Nothing here owns state: the
//! PR Review view keeps the depth, the open tab and the quiz answers, and
//! the callbacks tell it what the reviewer did.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Disableable as _, Icon, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, FontWeight, Hsla, Image, ObjectFit, ScrollHandle, SharedString, Window, div,
    img, px,
};
use tempest_core::pr::understanding::{
    AnchoredNote, AttentionLevel, ClaimProvenance, CritiqueFinding, CritiqueSeverity, GuideChapter,
    IntentSource, NoteKind, QuizLayer, QuizQuestion, ReviewGuideV1, RiskLevel, RollbackKind,
    VerificationSummary,
};

use tempest_ui::theme;
use tempest_ui::widgets::button;

// --- State and callbacks ---

/// How much of the orientation brief is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BriefDepth {
    Brief,
    Standard,
    Deep,
}

impl BriefDepth {
    pub const ALL: [BriefDepth; 3] = [Self::Brief, Self::Standard, Self::Deep];

    pub fn label(self) -> &'static str {
        match self {
            Self::Brief => "Brief",
            Self::Standard => "Standard",
            Self::Deep => "Deep",
        }
    }
}

/// The tab open in the post-pass drawer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostPassTab {
    Critique,
    Quiz,
}

/// The reviewer's answers to the self-check quiz.
#[derive(Clone, Debug, Default)]
pub struct QuizProgress {
    /// `question.id` to the index of the option chosen.
    pub answers: HashMap<String, usize>,
    /// Ask only the questions whose hunks changed since the last pass.
    pub interdiff_only: bool,
    /// Whether finishing the quiz has been recorded already.
    pub completed_logged: bool,
}

/// Go to a file, at a line when there is one.
pub type JumpFile = Rc<dyn Fn(String, Option<usize>, &mut Window, &mut App)>;
/// Something was pressed.
pub type Action = Rc<dyn Fn(&mut Window, &mut App)>;
/// A block (by kind or id) was rated helpful (`true`) or not.
pub type Rate = Rc<dyn Fn(String, bool, &mut Window, &mut App)>;
/// A depth was chosen for the brief.
pub type SetDepth = Rc<dyn Fn(BriefDepth, &mut Window, &mut App)>;
/// Open a Mermaid diagram: `title`, `mermaid`.
pub type OpenDiagram = Rc<dyn Fn(String, String, &mut Window, &mut App)>;
/// Set the inline Mermaid diagram zoom mode.
pub type SetDiagramZoom = Rc<dyn Fn(DiagramZoom, &mut Window, &mut App)>;
/// A post-pass tab was chosen.
pub type SelectTab = Rc<dyn Fn(PostPassTab, &mut Window, &mut App)>;
/// A quiz option was chosen: `question_id`, `option_idx`.
pub type AnswerQuiz = Rc<dyn Fn(String, usize, &mut Window, &mut App)>;
/// Something was asked of one critique finding.
pub type CritiqueAction = Rc<dyn Fn(CritiqueFinding, &mut Window, &mut App)>;

/// Inline zoom mode for the orientation brief's Mermaid diagram.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DiagramZoom {
    /// Fit inside the card's width and viewport height.
    Fit,
    /// Explicit scale factor relative to the diagram's natural logical size (`1.0` = 100%).
    Scale(f32),
}

impl Default for DiagramZoom {
    fn default() -> Self {
        Self::Scale(1.)
    }
}

impl DiagramZoom {
    pub const STEPS: &'static [f32] = &[0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 2.5, 3.0];
    pub const MIN_SCALE: f32 = 0.25;
    pub const MAX_SCALE: f32 = 3.0;

    /// Next larger zoom step, using the measured `fitted_scale` when in [`Self::Fit`]
    /// so zooming in from Fit always enlarges what is currently on screen.
    pub fn step_in_from(self, fitted_scale: Option<f32>) -> Option<Self> {
        let current = match self {
            Self::Scale(s) => s,
            Self::Fit => fitted_scale.unwrap_or(1.0),
        };
        Self::STEPS.iter().copied().find(|&step| step > current + 0.01).map(Self::Scale)
    }

    /// Next smaller zoom step, using the measured `fitted_scale` when in [`Self::Fit`]
    /// so zooming out from Fit never enlarges a fitted diagram.
    pub fn step_out_from(self, fitted_scale: Option<f32>) -> Option<Self> {
        let current = match self {
            Self::Scale(s) => s,
            Self::Fit => fitted_scale?,
        };
        Self::STEPS.iter().rev().copied().find(|&step| step < current - 0.01).map(Self::Scale)
    }

    pub fn label(self) -> String {
        match self {
            Self::Fit => "Fit".to_owned(),
            Self::Scale(s) => format!("{}%", (s * 100.).round() as u32),
        }
    }
}

/// Minimum and maximum inline viewport heights (excluding padding) for compact
/// and expanded states. Generous defaults keep diagrams legible from the start.
const DIAGRAM_COMPACT_MIN_H: f32 = 160.;
const DIAGRAM_COMPACT_MAX_H: f32 = 560.;
const DIAGRAM_EXPANDED_MIN_H: f32 = 240.;
const DIAGRAM_EXPANDED_MAX_H: f32 = 1100.;
const DIAGRAM_VIEWPORT_PADDING: f32 = 24.;

fn diagram_content_height(natural_height: f32, zoom: DiagramZoom) -> f32 {
    match zoom {
        DiagramZoom::Fit => natural_height,
        DiagramZoom::Scale(scale) => (natural_height * scale).max(1.),
    }
}

fn diagram_viewport_height(natural_height: f32, zoom: DiagramZoom, expanded: bool) -> f32 {
    let content_h = diagram_content_height(natural_height, zoom);
    if expanded && !matches!(zoom, DiagramZoom::Fit) {
        content_h.clamp(DIAGRAM_EXPANDED_MIN_H, DIAGRAM_EXPANDED_MAX_H)
    } else {
        content_h.clamp(DIAGRAM_COMPACT_MIN_H, DIAGRAM_COMPACT_MAX_H)
    }
}

/// Current inline rendering and viewport state for the guide's Mermaid diagram.
pub struct DiagramViewState<'a> {
    pub render: &'a InlineDiagram,
    pub expanded: bool,
    pub zoom: DiagramZoom,
    pub scroll: &'a ScrollHandle,
}

/// Inline rasterization state for the orientation brief's Mermaid diagram.
#[derive(Clone, Default)]
pub enum InlineDiagram {
    #[default]
    Loading,
    Ready {
        image: Arc<Image>,
        width: f32,
        height: f32,
    },
    Failed(String),
}

#[derive(Clone)]
pub struct BriefCallbacks {
    pub on_set_depth: SetDepth,
    pub on_jump_file: JumpFile,
    pub on_update_interdiff: Action,
    pub on_rebuild: Action,
    /// `block_kind`, `helpful`.
    pub on_rate: Rate,
    /// Toggle between compact and expanded inline diagram height.
    pub on_toggle_diagram_expand: Action,
    /// Change the inline diagram zoom mode.
    pub on_set_diagram_zoom: SetDiagramZoom,
    /// Pop out to a browser tab: `title`, `mermaid`.
    pub on_open_diagram: OpenDiagram,
}

#[derive(Clone)]
pub struct NoteCallbacks {
    /// `note_id`, `helpful`.
    pub on_rate: Rate,
}

/// Why "Address in New Session" cannot run when `on_address` is `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressDisabledReason {
    /// The pull request is not checked out locally.
    NotCheckedOut,
    /// The local checkout is behind the pull request's latest commit.
    CheckoutBehind,
}

#[derive(Clone)]
pub struct PostPassCallbacks {
    pub on_select_tab: SelectTab,
    pub on_jump_file: JumpFile,
    /// `question_id`, `option_idx`.
    pub on_answer_quiz: AnswerQuiz,
    pub on_toggle_interdiff_quiz: Action,
    pub on_close: Action,
    /// Leave a finding on the pull request as a review comment; `None`
    /// while comments cannot be left (the diff is not the pull request's
    /// head, or it is closed).
    pub on_add_to_review: Option<CritiqueAction>,
    /// Start an agent in the pull request's worktree to address a finding;
    /// `None` until the pull request is checked out and up to date.
    pub on_address: Option<CritiqueAction>,
    /// Why `on_address` is disabled when it is `None`.
    pub address_disabled: Option<AddressDisabledReason>,
    /// The agent `on_address` starts, as it is named.
    pub address_agent: SharedString,
}

// --- Rules the components follow (kept pure, so they are tested) ---

/// Tooltip for the "Address in New Session" button on a critique finding.
pub fn address_critique_tooltip(agent: &str, disabled: Option<AddressDisabledReason>) -> String {
    match disabled {
        None => format!(
            "Starts a new {agent} session in the pull request's worktree to check and fix this"
        ),
        Some(AddressDisabledReason::NotCheckedOut) => {
            "Check out the pull request to have an agent address this".to_owned()
        }
        Some(AddressDisabledReason::CheckoutBehind) => {
            "This checkout is behind the pull request — update it before having an agent address this"
                .to_owned()
        }
    }
}

/// Whether the guide was built for a commit other than the PR's head. An
/// unknown head (empty) is never stale.
pub fn is_stale(guide: &ReviewGuideV1, current_head_oid: &str) -> bool {
    !current_head_oid.is_empty() && guide.head_oid != current_head_oid
}

/// Which background paragraphs show: `(narrow, deep)`.
///
/// - `Brief`: concise scan (no background paragraphs).
/// - `Standard`: PR-specific `narrow_background` only.
/// - `Deep`: adds the subsystem/architecture `deep_background` primer.
pub fn background_visibility(depth: BriefDepth, _mostly_familiar: bool) -> (bool, bool) {
    match depth {
        BriefDepth::Brief => (false, false),
        BriefDepth::Standard => (true, false),
        BriefDepth::Deep => (true, true),
    }
}

/// Whether the reading-order chapter roadmap shows inline on the Summary page.
pub fn shows_chapter_roadmap(depth: BriefDepth) -> bool {
    depth == BriefDepth::Deep
}

/// The "If this breaks" card is left out of the brief view.
pub fn shows_if_this_breaks(depth: BriefDepth) -> bool {
    depth != BriefDepth::Brief
}

/// The quiz questions asked: all of them, or with `interdiff_only` (and
/// something changed) those whose hunks changed.
pub fn visible_questions<'a>(
    quiz: &'a [QuizQuestion],
    progress: &QuizProgress,
    changed_hunk_hashes: &HashSet<String>,
) -> Vec<&'a QuizQuestion> {
    let filter = progress.interdiff_only && !changed_hunk_hashes.is_empty();
    quiz.iter()
        .filter(|question| {
            !filter
                || question
                    .hunk_hash
                    .as_ref()
                    .is_some_and(|hash| changed_hunk_hashes.contains(hash))
        })
        .collect()
}

/// How the quiz is going over the questions asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuizScore {
    pub correct: usize,
    pub answered: usize,
    pub total: usize,
}

impl QuizScore {
    pub fn complete(self) -> bool {
        self.total > 0 && self.answered == self.total
    }
}

pub fn quiz_score(questions: &[&QuizQuestion], progress: &QuizProgress) -> QuizScore {
    let mut score = QuizScore { correct: 0, answered: 0, total: questions.len() };
    for question in questions {
        if let Some(&chosen) = progress.answers.get(&question.id) {
            score.answered += 1;
            if chosen == question.correct_index {
                score.correct += 1;
            }
        }
    }
    score
}

fn severity_rank(severity: CritiqueSeverity) -> u8 {
    match severity {
        CritiqueSeverity::High => 0,
        CritiqueSeverity::Medium => 1,
        CritiqueSeverity::Low => 2,
    }
}

/// Critique findings, most severe first, otherwise as the agent ordered them.
pub fn ranked_critique(findings: &[CritiqueFinding]) -> Vec<&CritiqueFinding> {
    let mut ranked: Vec<_> = findings.iter().collect();
    ranked.sort_by_key(|finding| severity_rank(finding.severity));
    ranked
}

/// `A`, `B`, `C`…
pub fn option_letter(index: usize) -> char {
    u8::try_from(index).ok().filter(|i| *i < 26).map_or('?', |i| char::from(b'A' + i))
}

/// `path:line`, or the path alone when there is no line.
pub fn location_label(path: &str, line: usize) -> String {
    if line > 0 { format!("{path}:{line}") } else { path.to_owned() }
}

fn jump_line(line: usize) -> Option<usize> {
    (line > 0).then_some(line)
}

/// The parts of the verification pill: grounded, then the ungrounded and
/// unplaced counts when there are any.
pub fn verification_parts(summary: &VerificationSummary) -> Vec<(String, VerificationTone)> {
    let mut parts = vec![(format!("{} grounded", summary.grounded_claims), VerificationTone::Good)];
    if summary.ungrounded_claims > 0 {
        parts.push((
            format!("· {} ungrounded", summary.ungrounded_claims),
            VerificationTone::Warning,
        ));
    }
    if summary.unplaced_hunks_added > 0 {
        parts
            .push((format!("+{} unplaced", summary.unplaced_hunks_added), VerificationTone::Muted));
    }
    parts
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerificationTone {
    Good,
    Warning,
    Muted,
}

impl VerificationTone {
    fn color(self) -> Hsla {
        match self {
            Self::Good => theme::teal(),
            Self::Warning => theme::yellow(),
            Self::Muted => theme::overlay(),
        }
    }
}

// --- Labels and colours ---

fn attention_style(level: AttentionLevel) -> (&'static str, Hsla) {
    match level {
        AttentionLevel::Scrutinize => ("Scrutinize", theme::red()),
        AttentionLevel::Review => ("Review", theme::blue()),
        AttentionLevel::Skim => ("Skim", theme::overlay()),
    }
}

fn risk_style(level: RiskLevel) -> (&'static str, Hsla) {
    match level {
        RiskLevel::High => ("High risk", theme::red()),
        RiskLevel::Medium => ("Med risk", theme::yellow()),
        RiskLevel::Low => ("Low risk", theme::overlay()),
    }
}

fn note_kind_style(kind: NoteKind) -> (&'static str, Hsla) {
    match kind {
        NoteKind::Why => ("Why", theme::blue()),
        NoteKind::Invariant => ("Invariant", theme::yellow()),
        NoteKind::Tradeoff => ("Tradeoff", theme::mauve()),
        NoteKind::Unproven => ("Unproven", theme::red()),
    }
}

fn provenance_style(provenance: ClaimProvenance) -> (&'static str, Hsla) {
    match provenance {
        ClaimProvenance::Verified => ("Verified", theme::green()),
        ClaimProvenance::Author => ("Author", theme::teal()),
        ClaimProvenance::Inferred => ("Inferred", theme::overlay()),
    }
}

fn severity_style(severity: CritiqueSeverity) -> (&'static str, Hsla) {
    match severity {
        CritiqueSeverity::High => ("High", theme::red()),
        CritiqueSeverity::Medium => ("Medium", theme::yellow()),
        CritiqueSeverity::Low => ("Low", theme::blue()),
    }
}

fn source_label(source: IntentSource) -> &'static str {
    match source {
        IntentSource::Description => "Description",
        IntentSource::Commit => "Commit",
        IntentSource::Title => "Title",
    }
}

fn layer_label(layer: QuizLayer) -> &'static str {
    match layer {
        QuizLayer::DomainMapping => "Domain mapping",
        QuizLayer::DesignJustification => "Design justification",
        QuizLayer::ModificationCapacity => "Modification capacity",
        QuizLayer::OutputPrediction => "Output prediction",
    }
}

// --- Building blocks ---

/// A small rounded label tinted with `color`.
fn pill(text: impl Into<SharedString>, color: Hsla) -> gpui_kit::Div {
    div()
        .flex_none()
        .h(px(18.))
        .px(px(7.))
        .flex()
        .items_center()
        .rounded_full()
        .border_1()
        .border_color(color.opacity(0.45))
        .bg(color.opacity(0.12))
        .text_size(px(10.5))
        .text_color(color)
        .child(text.into())
}

/// A pill that can be chosen; the chosen one is filled.
fn choice_pill(
    id: impl Into<SharedString>,
    text: impl Into<SharedString>,
    selected: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let id: SharedString = id.into();
    let selector = id.to_string();
    div()
        .id(id)
        .debug_selector(move || selector)
        .flex_none()
        .h(px(20.))
        .px_2()
        .flex()
        .items_center()
        .rounded_full()
        .border_1()
        .cursor_pointer()
        .text_size(px(11.))
        .map(|pill| {
            if selected {
                pill.border_color(theme::blue())
                    .bg(theme::blue().opacity(0.18))
                    .text_color(theme::text())
            } else {
                pill.border_color(theme::surface1())
                    .text_color(theme::subtext())
                    .hover(|style| style.bg(theme::surface0()).text_color(theme::text()))
            }
        })
        .child(text.into())
}

const UNGROUNDED_ANCHOR_NOTE: &str = "This anchor could not be found in the diff";

/// Parts of a file-location chip tooltip: the full `path:line` (with line
/// breaks flattened so a malformed path cannot push the line suffix or
/// ungrounded warning offscreen) and an optional warning note when the anchor
/// is ungrounded. Kept separate so a path cannot spoof the ungrounded warning.
pub fn file_chip_tooltip_parts(
    path: &str,
    line: usize,
    grounded: bool,
) -> (String, Option<&'static str>) {
    let location = location_label(path, line).replace(['\r', '\n'], " ");
    (location, (!grounded).then_some(UNGROUNDED_ANCHOR_NOTE))
}

/// Display-width units for conservative tooltip budgeting (ASCII = 1, wider
/// Unicode scalars = 2).
fn char_display_units(ch: char) -> usize {
    if ch.is_ascii() { 1 } else { 2 }
}

/// Fits a flattened `path:line` string into `max_units` display cells. Returns
/// it unchanged when it fits; otherwise middle-truncates with `…`, favouring
/// the tail so the filename and `:line` suffix stay visible.
fn fit_tooltip_location(location: &str, max_units: usize) -> String {
    let total_units: usize = location.chars().map(char_display_units).sum();
    if total_units <= max_units || max_units == 0 {
        return location.to_owned();
    }
    let ellipsis_units = char_display_units('…');
    if max_units <= ellipsis_units {
        return "…".to_owned();
    }
    let available = max_units - ellipsis_units;
    let head_budget = available / 3;
    let tail_budget = available - head_budget;

    let mut head = String::new();
    let mut used_head = 0;
    for ch in location.chars() {
        let w = char_display_units(ch);
        if used_head + w > head_budget {
            break;
        }
        head.push(ch);
        used_head += w;
    }

    let mut tail_rev = Vec::new();
    let mut used_tail = 0;
    for ch in location.chars().rev() {
        let w = char_display_units(ch);
        if used_tail + w > tail_budget {
            break;
        }
        tail_rev.push(ch);
        used_tail += w;
    }
    tail_rev.reverse();
    let tail: String = tail_rev.into_iter().collect();
    format!("{head}…{tail}")
}

/// Maximum tooltip size and display-unit budget for a file chip, clamped to
/// fit inside the viewport both horizontally and vertically.
fn file_chip_tooltip_limits(
    viewport: gpui_kit::Size<gpui_kit::Pixels>,
    grounded: bool,
) -> (gpui_kit::Pixels, gpui_kit::Pixels, usize) {
    let max_w = (viewport.width - px(48.)).max(px(0.)).min(px(560.));
    let max_h = (viewport.height - px(48.)).max(px(0.));
    let inner_w = (f32::from(max_w) - 24.).max(0.);
    let warning_h = if grounded { 0. } else { 24. };
    let inner_h = (f32::from(max_h) - 16. - warning_h).max(0.);
    let units_per_line = (inner_w / 10.).floor().max(1.) as usize;
    let max_lines = (inner_h / 20.).floor().max(1.) as usize;
    (max_w, max_h, units_per_line.saturating_mul(max_lines))
}

fn file_chip_tooltip(
    selector: String,
    path: String,
    line: usize,
    grounded: bool,
) -> impl Fn(&mut Window, &mut App) -> gpui_kit::AnyView + 'static {
    move |window, cx| {
        let (max_w, max_h, max_units) = file_chip_tooltip_limits(window.viewport_size(), grounded);
        let (location, note) = file_chip_tooltip_parts(&path, line, grounded);
        let location = fit_tooltip_location(&location, max_units);
        let tooltip_selector = format!("{selector}-tooltip");
        let warning_selector = format!("{selector}-tooltip-warning");
        gpui_kit::component::tooltip::Tooltip::element(move |_, _| {
            let location = location.clone();
            let tooltip_selector = tooltip_selector.clone();
            let warning_selector = warning_selector.clone();
            div()
                .debug_selector(move || tooltip_selector)
                .min_w_0()
                .w_full()
                .max_h_full()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .min_w_0()
                        .min_h_0()
                        .w_full()
                        .overflow_hidden()
                        .font_family(tempest_ui::theme::mono_font())
                        .text_size(px(11.5))
                        .child(location),
                )
                .when_some(note, |col, note| {
                    col.child(
                        div()
                            .debug_selector(move || warning_selector)
                            .flex_none()
                            .min_w_0()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.))
                            .text_color(theme::yellow())
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .with_size(px(11.))
                                    .text_color(theme::yellow()),
                            )
                            .child(div().min_w_0().flex_1().child(note)),
                    )
                })
        })
        .max_w(max_w)
        .max_h(max_h)
        .build(window, cx)
    }
}

/// A file (at a line) that opens when clicked.
fn file_chip(
    id: impl Into<SharedString>,
    path: &str,
    line: usize,
    grounded: bool,
    on_jump: &JumpFile,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let on_jump = on_jump.clone();
    let target = path.to_owned();
    let id: SharedString = id.into();
    let selector = id.to_string();
    let line_selector = format!("{id}-line");
    let tooltip_selector = selector.clone();
    div()
        .id(id)
        .debug_selector(move || selector)
        .flex_none()
        .min_w_0()
        .max_w(px(320.))
        .h(px(20.))
        .px(px(6.))
        .flex()
        .items_center()
        .gap_1()
        .rounded_sm()
        .bg(theme::surface0())
        .overflow_hidden()
        .cursor_pointer()
        .font_family(tempest_ui::theme::mono_font())
        .text_size(px(11.))
        .text_color(theme::link())
        .hover(|style| style.bg(theme::surface1()))
        .tooltip(file_chip_tooltip(tooltip_selector, path.to_owned(), line, grounded))
        .child(
            div()
                .min_w_0()
                .flex()
                .items_center()
                .child(div().min_w_0().truncate().child(path.to_owned()))
                .when(line > 0, |el| {
                    el.child(
                        div()
                            .debug_selector(move || line_selector)
                            .flex_none()
                            .child(format!(":{line}")),
                    )
                }),
        )
        .when(!grounded, |chip| {
            chip.child(div().flex_none().text_color(theme::yellow()).child("?"))
        })
        .on_click(move |_, window, cx| on_jump(target.clone(), jump_line(line), window, cx))
}

/// Thumbs up and down for rating a block.
fn rate_buttons(id: &str, key: String, on_rate: &Rate) -> gpui_kit::Div {
    let rate = |helpful: bool| {
        let (on_rate, key) = (on_rate.clone(), key.clone());
        Button::new(SharedString::from(format!("{id}-{}", if helpful { "up" } else { "down" })))
            .ghost()
            .xsmall()
            .icon(if helpful { IconName::ThumbsUp } else { IconName::ThumbsDown })
            .tooltip(if helpful { "Helpful" } else { "Not helpful" })
            .on_click(move |_, window, cx| on_rate(key.clone(), helpful, window, cx))
    };
    div().flex_none().flex().items_center().child(rate(true)).child(rate(false))
}

/// A tooltip of plain text, for elements that are not kit buttons.
fn text_tooltip(
    text: &'static str,
) -> impl Fn(&mut Window, &mut App) -> gpui_kit::AnyView + 'static {
    move |window, cx| gpui_kit::component::tooltip::Tooltip::new(text).build(window, cx)
}

/// A box with a coloured bar down its left side.
fn accent_card(accent: Hsla) -> gpui_kit::Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .min_w_0()
        .px_3()
        .py_2()
        .rounded_md()
        .border_l_2()
        .border_color(accent)
        .bg(accent.opacity(0.07))
}

/// The small upper-case heading of a block.
fn heading(text: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::overlay())
        .child(text.into())
}

fn body_text(text: impl Into<SharedString>) -> gpui_kit::Div {
    div().min_w_0().text_size(px(12.5)).text_color(theme::subtext1()).child(text.into())
}

fn bullets(items: &[String], color: Hsla) -> gpui_kit::Div {
    div().flex().flex_col().gap(px(2.)).children(items.iter().map(|item| {
        div()
            .flex()
            .gap_2()
            .text_size(px(12.))
            .text_color(theme::subtext1())
            .child(div().flex_none().text_color(color).child("•"))
            .child(div().flex_1().child(item.clone()))
    }))
}

fn chips_row() -> gpui_kit::Div {
    div().flex().flex_wrap().items_center().gap_1()
}

// --- Orientation brief ---

/// The brief at the top of a guided review: what the PR is, what the author
/// asked for, what no one explained, and how it fails.
pub fn render_orientation_brief(
    guide: &ReviewGuideV1,
    current_head_oid: &str,
    depth: BriefDepth,
    mostly_familiar: bool,
    diagram: DiagramViewState<'_>,
    callbacks: &BriefCallbacks,
) -> AnyElement {
    let DiagramViewState {
        render: diagram_render,
        expanded: diagram_expanded,
        zoom: diagram_zoom,
        scroll: diagram_scroll,
    } = diagram;
    let orientation = &guide.orientation;
    let mut brief = div()
        .id("guide-brief")
        .debug_selector(|| "guide-brief".to_owned())
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(theme::surface0())
        .bg(theme::mantle());

    if is_stale(guide, current_head_oid) {
        let on_update = callbacks.on_update_interdiff.clone();
        let on_rebuild = callbacks.on_rebuild.clone();
        brief = brief.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(theme::yellow().opacity(0.12))
                .border_1()
                .border_color(theme::yellow().opacity(0.4))
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .with_size(px(14.))
                        .text_color(theme::yellow()),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(12.))
                        .text_color(theme::text())
                        .child("Guide built for earlier commit — PR has new commits"),
                )
                .child(
                    button("guide-update-interdiff", "Update for new commits")
                        .debug_selector(|| "guide-update-interdiff".to_owned())
                        .bg(theme::surface1())
                        .text_color(theme::text())
                        .on_click(move |_, window, cx| on_update(window, cx)),
                )
                .child(
                    button("guide-rebuild", "Full rebuild")
                        .on_click(move |_, window, cx| on_rebuild(window, cx)),
                ),
        );
    }

    if let Some(update) = &guide.interdiff_update {
        let prev_short: String = update.previous_head_oid.chars().take(7).collect();
        let mut card = accent_card(theme::blue())
            .id("guide-interdiff-summary")
            .debug_selector(|| "guide-interdiff-summary".to_owned())
            .child(div().flex().items_center().gap_2().child(heading("SINCE LAST GUIDE")).when(
                !prev_short.is_empty(),
                |row| {
                    row.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme::overlay())
                            .child(format!("from {prev_short}")),
                    )
                },
            ));
        if !update.headline.trim().is_empty() {
            card = card.child(body_text(update.headline.clone()).text_color(theme::text()));
        }
        if !update.what_changed.is_empty() {
            card = card.child(bullets(&update.what_changed, theme::subtext1()));
        }
        if !update.follow_ups.is_empty() {
            card = card.child(bullets(&update.follow_ups, theme::yellow()));
        }
        if !update.changed_files.is_empty() {
            card = card.child(chips_row().children(update.changed_files.iter().enumerate().map(
                |(i, path)| {
                    file_chip(
                        format!("guide-interdiff-file-{i}"),
                        path,
                        0,
                        true,
                        &callbacks.on_jump_file,
                    )
                },
            )));
        }
        brief = brief.child(card);
    }

    brief = brief.child(brief_header(guide, depth, callbacks));

    if !orientation.one_liner.is_empty() {
        brief = brief.child(
            div()
                .text_size(px(15.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(orientation.one_liner.clone()),
        );
    }

    // What the author wants looked at, and what they say is out of scope.
    let mut asked = div().flex().flex_col().gap_1();
    asked = match &orientation.feedback_wanted {
        Some(wanted) if !wanted.trim().is_empty() => asked.child(
            accent_card(theme::blue())
                .child(heading("FEEDBACK WANTED"))
                .child(body_text(wanted.clone()).text_color(theme::text())),
        ),
        _ => asked.child(
            div()
                .text_size(px(11.5))
                .text_color(theme::overlay())
                .child("Feedback wanted: not stated"),
        ),
    };
    if !orientation.non_goals.is_empty() {
        asked = asked.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .pt_1()
                .child(heading("NON-GOALS"))
                .child(bullets(&orientation.non_goals, theme::overlay())),
        );
    }
    brief = brief.child(asked);

    if let Some(split) = orientation.split_recommendation.as_ref().filter(|s| !s.trim().is_empty())
    {
        brief = brief.child(
            accent_card(theme::yellow())
                .child(heading("SPLIT ADVISOR"))
                .child(body_text(split.clone())),
        );
    }

    brief = brief.child(intent_map(guide, &callbacks.on_jump_file));

    let (narrow, deep) = background_visibility(depth, mostly_familiar);
    let narrow = narrow && !orientation.narrow_background.trim().is_empty();
    let deep = deep && !orientation.deep_background.trim().is_empty();
    if narrow {
        brief = brief.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(heading("BACKGROUND"))
                .child(body_text(orientation.narrow_background.clone())),
        );
    }
    if deep {
        brief = brief.child(
            div()
                .id("guide-deep-background")
                .debug_selector(|| "guide-deep-background".to_owned())
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(theme::surface0())
                .bg(theme::base())
                .child(heading("SUBSYSTEM CONTEXT"))
                .child(
                    body_text(orientation.deep_background.clone()).text_color(theme::subtext1()),
                ),
        );
    }

    if let Some(breaks) =
        orientation.if_this_breaks.as_ref().filter(|_| shows_if_this_breaks(depth))
    {
        let (door, color) = match breaks.rollback_kind {
            RollbackKind::TwoWay => ("Two-way door", theme::green()),
            RollbackKind::OneWay => ("One-way door", theme::red()),
        };
        let mut card = accent_card(color).child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(heading("IF THIS BREAKS"))
                .child(pill(door, color)),
        );
        if !breaks.recovery_steps.is_empty() {
            card = card.child(div().flex().flex_col().gap(px(2.)).children(
                breaks.recovery_steps.iter().enumerate().map(|(i, step)| {
                    div()
                        .flex()
                        .gap_2()
                        .text_size(px(12.))
                        .text_color(theme::subtext1())
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme::overlay())
                                .child(format!("{}.", i + 1)),
                        )
                        .child(div().flex_1().child(step.clone()))
                }),
            ));
        }
        if !breaks.observability.trim().is_empty() {
            card = card.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::subtext())
                    .child(format!("How you'd notice: {}", breaks.observability)),
            );
        }
        brief = brief.child(card);
    }

    if let Some(diagram) = &guide.diagram {
        let on_open = callbacks.on_open_diagram.clone();
        let on_toggle_expand = callbacks.on_toggle_diagram_expand.clone();
        let on_set_zoom = callbacks.on_set_diagram_zoom.clone();
        let title = if diagram.caption.trim().is_empty() {
            format!("PR #{} diagram", guide.number)
        } else {
            diagram.caption.clone()
        };
        let mermaid = diagram.mermaid.clone();
        let diagram_ready = matches!(diagram_render, InlineDiagram::Ready { .. });
        let can_expand = !matches!(diagram_zoom, DiagramZoom::Fit)
            && matches!(
                diagram_render,
                InlineDiagram::Ready { height, .. }
                    if diagram_expanded
                        || diagram_content_height(*height, diagram_zoom) > DIAGRAM_COMPACT_MAX_H
            );

        let mut header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .child(heading("DIAGRAM"))
            .child(div().flex_1());
        if diagram_ready {
            let fitted_scale = match diagram_render {
                InlineDiagram::Ready { width, height, .. }
                    if matches!(diagram_zoom, DiagramZoom::Fit) =>
                {
                    let bounds = diagram_scroll.bounds();
                    let bw = f32::from(bounds.size.width);
                    let bh = f32::from(bounds.size.height);
                    if bw > 1. && bh > 1. && *width > 0. && *height > 0. {
                        let avail_w = (bw - DIAGRAM_VIEWPORT_PADDING).max(1.);
                        let avail_h = (bh - DIAGRAM_VIEWPORT_PADDING).max(1.);
                        Some((avail_w / *width).min(avail_h / *height).min(1.))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            let next_out = diagram_zoom.step_out_from(fitted_scale);
            let next_in = diagram_zoom.step_in_from(fitted_scale);
            let is_fit = matches!(diagram_zoom, DiagramZoom::Fit);
            let out_cb = on_set_zoom.clone();
            let reset_cb = on_set_zoom.clone();
            let in_cb = on_set_zoom.clone();
            let fit_cb = on_set_zoom;
            let next_fit = if is_fit { DiagramZoom::Scale(1.) } else { DiagramZoom::Fit };

            let zoom_out_btn = button("guide-diagram-zoom-out", "−")
                .px_1p5()
                .tooltip(text_tooltip("Zoom out"))
                .when(next_out.is_none(), |el| el.opacity(0.4).cursor_default())
                .when_some(next_out, |el, target| {
                    el.on_click(move |_, window, cx| out_cb(target, window, cx))
                });
            let zoom_reset_btn = button("guide-diagram-zoom-reset", diagram_zoom.label())
                .px_2()
                .text_size(px(11.))
                .tooltip(text_tooltip("Reset zoom to 100%"))
                .on_click(move |_, window, cx| reset_cb(DiagramZoom::Scale(1.), window, cx));
            let zoom_in_btn = button("guide-diagram-zoom-in", "+")
                .px_1p5()
                .tooltip(text_tooltip("Zoom in"))
                .when(next_in.is_none(), |el| el.opacity(0.4).cursor_default())
                .when_some(next_in, |el, target| {
                    el.on_click(move |_, window, cx| in_cb(target, window, cx))
                });
            let zoom_fit_btn = button("guide-diagram-zoom-fit", "Fit")
                .tooltip(text_tooltip(if is_fit {
                    "Show at 100% size"
                } else {
                    "Fit diagram to card"
                }))
                .when(is_fit, |el| {
                    el.bg(theme::blue().opacity(0.16))
                        .border_color(theme::blue().opacity(0.5))
                        .text_color(theme::blue())
                })
                .on_click(move |_, window, cx| fit_cb(next_fit, window, cx));

            header = header
                .child(zoom_out_btn)
                .child(zoom_reset_btn)
                .child(zoom_in_btn)
                .child(zoom_fit_btn);
        }
        if can_expand {
            let toggle = on_toggle_expand.clone();
            header = header.child(
                button("guide-diagram-expand", if diagram_expanded { "Compact" } else { "Expand" })
                    .on_click(move |_, window, cx| toggle(window, cx)),
            );
        }
        header = header
            .child(button("guide-open-diagram", "Pop out").on_click(move |_, window, cx| {
                on_open(title.clone(), mermaid.clone(), window, cx)
            }));

        let mut strip = div()
            .id("guide-diagram-card")
            .debug_selector(|| "guide-diagram-card".to_owned())
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(theme::surface0())
            .child(header);
        if !diagram.caption.trim().is_empty() {
            strip = strip.child(body_text(diagram.caption.clone()));
        }

        let diagram_body: AnyElement = match diagram_render {
            InlineDiagram::Loading => div()
                .id("guide-diagram-loading")
                .debug_selector(|| "guide-diagram-loading".to_owned())
                .w_full()
                .h(px(160.))
                .rounded_md()
                .border_1()
                .border_color(theme::surface0())
                .bg(theme::mantle())
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child("Rendering diagram…")
                .into_any_element(),
            InlineDiagram::Ready { image, width, height } => {
                let viewport_h = diagram_viewport_height(*height, diagram_zoom, diagram_expanded);
                let toggle = on_toggle_expand;
                match diagram_zoom {
                    DiagramZoom::Fit => div()
                        .id("guide-diagram-inline")
                        .debug_selector(|| "guide-diagram-inline".to_owned())
                        .w_full()
                        .p_3()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface0())
                        .bg(theme::mantle())
                        .overflow_hidden()
                        .track_scroll(diagram_scroll)
                        .flex()
                        .justify_center()
                        .when(can_expand, |el| {
                            el.cursor_pointer().on_click(move |_, window, cx| toggle(window, cx))
                        })
                        .child(
                            div()
                                .id("guide-diagram-canvas")
                                .debug_selector(|| "guide-diagram-canvas".to_owned())
                                .w_full()
                                .max_w(px(*width))
                                .h(px(viewport_h))
                                .child(
                                    img(image.clone()).object_fit(ObjectFit::Contain).size_full(),
                                ),
                        )
                        .into_any_element(),
                    DiagramZoom::Scale(scale) => {
                        let scaled_w = (*width * scale).max(1.);
                        let scaled_h = (*height * scale).max(1.);
                        let stage_w = scaled_w + DIAGRAM_VIEWPORT_PADDING;
                        let stage_h = scaled_h + DIAGRAM_VIEWPORT_PADDING;
                        let needs_y_scroll = scaled_h > viewport_h + 0.5;
                        div()
                            .id("guide-diagram-inline")
                            .debug_selector(|| "guide-diagram-inline".to_owned())
                            .w_full()
                            .h(px(viewport_h + DIAGRAM_VIEWPORT_PADDING))
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface0())
                            .bg(theme::mantle())
                            .when(needs_y_scroll, |el| el.overflow_scroll())
                            .when(!needs_y_scroll, |el| el.overflow_x_scroll())
                            .track_scroll(diagram_scroll)
                            .when(can_expand, |el| {
                                el.cursor_pointer()
                                    .on_click(move |_, window, cx| toggle(window, cx))
                            })
                            .child(
                                div()
                                    .w(px(stage_w))
                                    .min_w_full()
                                    .h(px(stage_h))
                                    .min_h_full()
                                    .p_3()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        div()
                                            .id("guide-diagram-canvas")
                                            .debug_selector(|| "guide-diagram-canvas".to_owned())
                                            .flex_none()
                                            .w(px(scaled_w))
                                            .h(px(scaled_h))
                                            .child(
                                                img(image.clone()).w(px(scaled_w)).h(px(scaled_h)),
                                            ),
                                    ),
                            )
                            .into_any_element()
                    }
                }
            }
            InlineDiagram::Failed(error) => div()
                .id("guide-diagram-fallback")
                .debug_selector(|| "guide-diagram-fallback".to_owned())
                .w_full()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(theme::surface0())
                .bg(theme::crust())
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_size(px(11.)).text_color(theme::overlay()).child(error.clone()))
                .child(
                    div()
                        .font_family(tempest_ui::theme::mono_font())
                        .text_size(px(11.))
                        .text_color(theme::subtext1())
                        .child(diagram.mermaid.clone()),
                )
                .into_any_element(),
        };
        strip = strip.child(diagram_body);

        if !diagram.node_links.is_empty() {
            strip = strip.child(chips_row().children(diagram.node_links.iter().enumerate().map(
                |(i, link)| {
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::overlay())
                                .child(link.node_id.clone()),
                        )
                        .child(file_chip(
                            format!("guide-diagram-node-{i}"),
                            &link.path,
                            link.line,
                            link.grounded,
                            &callbacks.on_jump_file,
                        ))
                },
            )));
        }
        brief = brief.child(strip);
    }

    if shows_chapter_roadmap(depth) && !guide.chapters.is_empty() {
        let mut roadmap = div()
            .id("guide-chapter-roadmap")
            .debug_selector(|| "guide-chapter-roadmap".to_owned())
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(theme::surface0())
            .bg(theme::base())
            .child(heading("CHAPTER ROADMAP"));
        for (ci, chapter) in guide.chapters.iter().enumerate() {
            let mut item = div()
                .flex()
                .flex_col()
                .gap_1()
                .when(ci > 0, |el| el.pt_2().border_t_1().border_color(theme::surface0()))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(format!("{}. {}", ci + 1, chapter.title)),
                        )
                        .child(render_chapter_badges(chapter)),
                );
            if !chapter.summary.trim().is_empty() {
                item = item.child(body_text(chapter.summary.clone()));
            }
            if !chapter.unproven.is_empty() {
                item = item.child(bullets(&chapter.unproven, theme::yellow()));
            }
            if !chapter.files.is_empty() {
                item = item.child(chips_row().children(chapter.files.iter().enumerate().map(
                    |(fi, file)| {
                        file_chip(
                            format!("guide-roadmap-{ci}-file-{fi}"),
                            &file.path,
                            0,
                            true,
                            &callbacks.on_jump_file,
                        )
                    },
                )));
            }
            roadmap = roadmap.child(item);
        }
        brief = brief.child(roadmap);
    }

    brief.into_any_element()
}

fn brief_header(
    guide: &ReviewGuideV1,
    depth: BriefDepth,
    callbacks: &BriefCallbacks,
) -> gpui_kit::Div {
    let mut verification = div()
        .flex_none()
        .h(px(18.))
        .px(px(7.))
        .flex()
        .items_center()
        .gap_1()
        .rounded_full()
        .border_1()
        .border_color(theme::surface1())
        .text_size(px(10.5));
    for (text, tone) in verification_parts(&guide.verification) {
        verification = verification.child(div().text_color(tone.color()).child(text));
    }

    let mut depths = div().flex_none().flex().items_center().gap_1();
    for choice in BriefDepth::ALL {
        let on_set = callbacks.on_set_depth.clone();
        depths = depths.child(
            choice_pill(format!("guide-depth-{}", choice.label()), choice.label(), choice == depth)
                .on_click(move |_, window, cx| on_set(choice, window, cx)),
        );
    }

    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(heading("PR ORIENTATION"))
        .when(!guide.agent_used.is_empty(), |row| {
            row.child(pill(guide.agent_used.clone(), theme::mauve()))
        })
        .child(verification)
        .child(div().flex_1())
        .child(depths)
        .child(rate_buttons("guide-brief-rate", "orientation".to_owned(), &callbacks.on_rate))
}

fn intent_map(guide: &ReviewGuideV1, on_jump: &JumpFile) -> gpui_kit::Div {
    let claims: Vec<_> = guide.intent_map.claims.iter().filter(|c| c.verified_verbatim).collect();
    let unexplained = &guide.intent_map.unexplained_files;
    let mut block = div().flex().flex_col().gap_2();
    if claims.is_empty() && unexplained.is_empty() {
        return block;
    }
    if !claims.is_empty() {
        block = block.child(heading("WHAT THE AUTHOR SAYS IT DOES"));
    }
    for (i, claim) in claims.into_iter().enumerate() {
        block = block.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .pl_3()
                .border_l_1()
                .border_color(theme::surface2())
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(12.5))
                                .text_color(theme::text())
                                .child(format!("“{}”", claim.quote.trim())),
                        )
                        .child(pill(source_label(claim.source), theme::teal())),
                )
                .when(!claim.files.is_empty(), |quote| {
                    quote.child(chips_row().children(claim.files.iter().enumerate().map(
                        |(j, path)| {
                            file_chip(format!("guide-intent-{i}-{j}"), path, 0, true, on_jump)
                        },
                    )))
                }),
        );
    }
    if !unexplained.is_empty() {
        block = block.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(theme::red().opacity(0.6))
                .bg(theme::red().opacity(0.08))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .with_size(px(14.))
                                .text_color(theme::red()),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::text())
                                .child(
                                    "Unexplained files — nothing the author wrote mentions these:",
                                ),
                        ),
                )
                .child(chips_row().children(unexplained.iter().enumerate().map(|(i, path)| {
                    file_chip(format!("guide-unexplained-{i}"), path, 0, true, on_jump)
                }))),
        );
    }
    block
}

// --- Chapters ---

/// Attention, risk and critical-path marks, for the sidebar and the chapter header.
pub fn render_chapter_badges(chapter: &GuideChapter) -> AnyElement {
    let (attention, attention_color) = attention_style(chapter.attention);
    let (risk, risk_color) = risk_style(chapter.risk);
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .child(pill(attention, attention_color))
        .child(pill(risk, risk_color))
        .when(chapter.on_critical_path, |row| {
            row.child(
                div()
                    .id(SharedString::from(format!("guide-critical-{}", chapter.id)))
                    .flex_none()
                    .h(px(18.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(3.))
                    .rounded_full()
                    .bg(theme::yellow().opacity(0.15))
                    .text_size(px(10.5))
                    .text_color(theme::yellow())
                    .child(Icon::new(IconName::Star).with_size(px(10.)))
                    .child("5m")
                    .tooltip(text_tooltip(
                        "On the critical path: read this if you only have five minutes",
                    )),
            )
        })
        .into_any_element()
}

/// The head of a chapter in the guided diff: what it is, what was not
/// verified, and a worked example through it.
pub fn render_chapter_header(
    chapter: &GuideChapter,
    show_traced: bool,
    on_toggle_traced: Action,
    on_jump_file: JumpFile,
    on_ask_chapter: Action,
) -> AnyElement {
    let id = &chapter.id;
    let mut header = div()
        .id(SharedString::from(format!("guide-chapter-{id}")))
        .debug_selector({
            let selector = format!("guide-chapter-{id}");
            move || selector
        })
        .flex()
        .flex_col()
        .gap_2()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(theme::surface0())
        .bg(theme::mantle())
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
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child(chapter.title.clone()),
                )
                .child(render_chapter_badges(chapter))
                .child(
                    button(format!("guide-chapter-ask-{id}"), "Ask about chapter")
                        .on_click(move |_, window, cx| on_ask_chapter(window, cx)),
                ),
        );
    if !chapter.summary.trim().is_empty() {
        header = header.child(body_text(chapter.summary.clone()));
    }

    if !chapter.unproven.is_empty() {
        header = header.child(
            accent_card(theme::yellow())
                .child(heading("NOT VERIFIED IN THIS CHAPTER:"))
                .child(bullets(&chapter.unproven, theme::yellow())),
        );
    }

    if let Some(example) = &chapter.traced_example {
        let label =
            format!("Example trace ({})", if example.captured { "Captured" } else { "Inferred" });
        let toggle = div()
            .id(SharedString::from(format!("guide-trace-toggle-{id}")))
            .flex()
            .items_center()
            .gap_1()
            .cursor_pointer()
            .text_size(px(12.))
            .text_color(theme::subtext1())
            .hover(|style| style.text_color(theme::text()))
            .child(
                Icon::new(if show_traced { IconName::ChevronDown } else { IconName::ChevronRight })
                    .with_size(px(12.)),
            )
            .child(label)
            .on_click(move |_, window, cx| on_toggle_traced(window, cx));
        let mut card = div()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(theme::surface0())
            .child(toggle);
        if show_traced {
            let labelled = |label: &'static str, value: &str| {
                div()
                    .flex()
                    .gap_2()
                    .text_size(px(12.))
                    .child(div().flex_none().w(px(48.)).text_color(theme::overlay()).child(label))
                    .child(
                        div()
                            .flex_1()
                            .font_family(tempest_ui::theme::mono_font())
                            .text_size(px(11.5))
                            .text_color(theme::text())
                            .child(value.to_owned()),
                    )
            };
            if !example.input.trim().is_empty() {
                card = card.child(labelled("Input", &example.input));
            }
            for (i, step) in example.steps.iter().enumerate() {
                card = card.child(
                    div()
                        .flex()
                        .items_start()
                        .gap_2()
                        .text_size(px(12.))
                        .child(
                            div()
                                .flex_none()
                                .w(px(18.))
                                .text_color(theme::overlay())
                                .child(format!("{}.", i + 1)),
                        )
                        .when(!step.path.is_empty(), |row| {
                            row.child(file_chip(
                                format!("guide-trace-{id}-{i}"),
                                &step.path,
                                step.line,
                                step.grounded,
                                &on_jump_file,
                            ))
                        })
                        .child(
                            div().flex_1().text_color(theme::subtext1()).child(step.detail.clone()),
                        ),
                );
            }
            if !example.before_output.trim().is_empty() || !example.after_output.trim().is_empty() {
                card = card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .pt_1()
                        .font_family(tempest_ui::theme::mono_font())
                        .text_size(px(11.5))
                        .child(div().text_color(theme::red()).child(example.before_output.clone()))
                        .child(div().text_color(theme::overlay()).child("→"))
                        .child(
                            div().text_color(theme::green()).child(example.after_output.clone()),
                        ),
                );
            }
        }
        header = header.child(card);
    }

    header.into_any_element()
}

// --- Anchored notes ---

/// A note pinned to a line of the diff.
pub fn render_anchored_note_card(
    note_id: String,
    note: &AnchoredNote,
    callbacks: &NoteCallbacks,
) -> AnyElement {
    let (kind, color) = note_kind_style(note.kind);
    let (provenance, provenance_color) = provenance_style(note.provenance);
    div()
        .id(SharedString::from(format!("guide-note-{note_id}")))
        .debug_selector({
            let selector = format!("guide-note-{note_id}");
            move || selector
        })
        .flex()
        .flex_col()
        .gap_1()
        .mx_2()
        .my_1()
        .px_3()
        .py(px(6.))
        .rounded_md()
        .border_l_2()
        .border_color(color)
        .bg(theme::surface0().opacity(0.6))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(pill(kind, color))
                .child(pill(provenance, provenance_color))
                .when(!note.grounded, |row| {
                    row.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme::overlay())
                            .child("unverified anchor"),
                    )
                })
                .child(div().flex_1())
                .child(rate_buttons(
                    &format!("guide-note-rate-{note_id}"),
                    note_id.clone(),
                    &callbacks.on_rate,
                )),
        )
        .child(div().text_size(px(12.)).text_color(theme::text()).child(note.body.clone()))
        .into_any_element()
}

// --- Post-pass drawer ---

/// What the guide held back until the reviewer made their own pass: the
/// agent's critique and a quiz on the change.
pub fn render_post_pass_drawer(
    guide: &ReviewGuideV1,
    active_tab: PostPassTab,
    quiz: &QuizProgress,
    changed_hunk_hashes: &HashSet<String>,
    loading: bool,
    callbacks: &PostPassCallbacks,
) -> AnyElement {
    let questions = visible_questions(&guide.post_pass.quiz, quiz, changed_hunk_hashes);
    let score = quiz_score(&questions, quiz);

    let tab = |which: PostPassTab, label: String| {
        let on_select = callbacks.on_select_tab.clone();
        let id = match which {
            PostPassTab::Critique => "guide-post-tab-critique",
            PostPassTab::Quiz => "guide-post-tab-quiz",
        };
        choice_pill(id, label, which == active_tab)
            .on_click(move |_, window, cx| on_select(which, window, cx))
    };
    let on_close = callbacks.on_close.clone();
    let header = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .border_b_1()
        .border_color(theme::surface0())
        .child(heading("POST-PASS VERIFICATION (HELD BACK)"))
        .child(tab(
            PostPassTab::Critique,
            format!("AI Critique ({})", guide.post_pass.critique.len()),
        ))
        .child(tab(
            PostPassTab::Quiz,
            format!("Self-Check Quiz ({}/{})", score.correct, score.total),
        ))
        .child(div().flex_1())
        .child(
            Button::new("guide-post-close")
                .ghost()
                .xsmall()
                .icon(IconName::X)
                .tooltip("Close")
                .on_click(move |_, window, cx| on_close(window, cx)),
        );

    let content = match active_tab {
        PostPassTab::Critique => critique_tab(guide, loading, callbacks),
        PostPassTab::Quiz => {
            quiz_tab(&questions, score, quiz, changed_hunk_hashes, loading, callbacks)
        }
    };

    div()
        .id("guide-post-pass")
        .debug_selector(|| "guide-post-pass".to_owned())
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::mantle())
        .border_t_1()
        .border_color(theme::surface1())
        .child(header)
        .child(
            div()
                .id("guide-post-pass-body")
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_y_scroll()
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(content),
        )
        .into_any_element()
}

fn critique_tab(
    guide: &ReviewGuideV1,
    loading: bool,
    callbacks: &PostPassCallbacks,
) -> gpui_kit::Div {
    let findings = ranked_critique(&guide.post_pass.critique);
    if findings.is_empty() {
        if loading {
            return div().child(
                div()
                    .id("guide-post-pass-loading")
                    .debug_selector(|| "guide-post-pass-loading".to_owned())
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Building critique…"),
            );
        }
        return div().text_size(px(12.)).text_color(theme::overlay()).child("No issues flagged");
    }
    div().w_full().min_w_0().flex().flex_col().gap_2().children(
        findings.into_iter().enumerate().map(|(i, finding)| {
            let (severity, color) = severity_style(finding.severity);
            accent_card(color)
                .debug_selector(move || format!("guide-critique-card-{i}"))
                .w_full()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .min_w_0()
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(pill(severity, color))
                                .when(!finding.grounded, |row| {
                                    row.child(pill("ungrounded", theme::overlay()))
                                }),
                        )
                        .when(!finding.path.is_empty(), |row| {
                            row.child(
                                file_chip(
                                    format!("guide-critique-{i}"),
                                    &finding.path,
                                    finding.line,
                                    finding.grounded,
                                    &callbacks.on_jump_file,
                                )
                                .flex_shrink(1.)
                                .max_w_full(),
                            )
                        }),
                )
                .child(
                    div()
                        .debug_selector(move || format!("guide-critique-title-{i}"))
                        .min_w_0()
                        .w_full()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text())
                        .child(finding.title.clone()),
                )
                .child(body_text(finding.explanation.clone()))
                .child(critique_actions(i, finding, callbacks))
        }),
    )
}

/// What can be done with one finding: leave it on the pull request, or
/// have an agent address it.
fn critique_actions(
    i: usize,
    finding: &CritiqueFinding,
    callbacks: &PostPassCallbacks,
) -> gpui_kit::Div {
    let review_tip = if callbacks.on_add_to_review.is_some() {
        "Opens a review comment with this finding, to edit and add to your review"
    } else {
        "Comments can be left only while the pull request is open"
    };
    let address_tip: SharedString = address_critique_tooltip(
        &callbacks.address_agent,
        if callbacks.on_address.is_some() {
            None
        } else {
            Some(callbacks.address_disabled.unwrap_or(AddressDisabledReason::NotCheckedOut))
        },
    )
    .into();
    let add = callbacks.on_add_to_review.clone();
    let address = callbacks.on_address.clone();
    let (for_add, for_address) = (finding.clone(), finding.clone());
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .pt_1()
        .child(
            Button::new(SharedString::from(format!("guide-critique-review-{i}")))
                .xsmall()
                .outline()
                .icon(IconName::MessageSquare)
                .label("Add to Review")
                .tooltip(review_tip)
                .disabled(add.is_none())
                .debug_selector(move || format!("guide-critique-review-{i}"))
                .on_click(move |_, window, cx| {
                    if let Some(add) = &add {
                        add(for_add.clone(), window, cx);
                    }
                }),
        )
        .child(
            Button::new(SharedString::from(format!("guide-critique-address-{i}")))
                .xsmall()
                .outline()
                .icon(IconName::Bot)
                .label("Address in New Session")
                .tooltip(address_tip)
                .disabled(address.is_none())
                .debug_selector(move || format!("guide-critique-address-{i}"))
                .on_click(move |_, window, cx| {
                    if let Some(address) = &address {
                        address(for_address.clone(), window, cx);
                    }
                }),
        )
}

fn quiz_tab(
    questions: &[&QuizQuestion],
    score: QuizScore,
    progress: &QuizProgress,
    changed_hunk_hashes: &HashSet<String>,
    loading: bool,
    callbacks: &PostPassCallbacks,
) -> gpui_kit::Div {
    let mut tab = div().flex().flex_col().gap_3().child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .text_size(px(11.5))
                    .text_color(theme::overlay())
                    .child("Private self-check — never posted to GitHub"),
            )
            .when(!changed_hunk_hashes.is_empty(), |row| {
                let on_toggle = callbacks.on_toggle_interdiff_quiz.clone();
                row.child(
                    choice_pill("guide-quiz-interdiff", "Interdiff only", progress.interdiff_only)
                        .tooltip(text_tooltip(
                            "Ask only about hunks that changed since your last pass",
                        ))
                        .on_click(move |_, window, cx| on_toggle(window, cx)),
                )
            }),
    );

    if questions.is_empty() {
        if loading {
            return tab.child(
                div()
                    .id("guide-post-pass-loading")
                    .debug_selector(|| "guide-post-pass-loading".to_owned())
                    .text_size(px(12.))
                    .text_color(theme::overlay())
                    .child("Building self-check quiz…"),
            );
        }
        return tab.child(div().text_size(px(12.)).text_color(theme::overlay()).child(
            if progress.interdiff_only {
                "No questions about the hunks that changed"
            } else {
                "No questions in this guide"
            },
        ));
    }

    for (qi, question) in questions.iter().enumerate() {
        tab = tab.child(quiz_question(
            qi,
            question,
            progress.answers.get(&question.id).copied(),
            callbacks,
        ));
    }

    if score.complete() {
        let color = if score.correct == score.total {
            theme::green()
        } else if score.correct * 2 >= score.total {
            theme::yellow()
        } else {
            theme::red()
        };
        tab = tab.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(color.opacity(0.12))
                .border_1()
                .border_color(color.opacity(0.4))
                .text_size(px(12.5))
                .text_color(theme::text())
                .child(format!("Score: {} of {} correct", score.correct, score.total)),
        );
    }
    tab
}

fn quiz_question(
    qi: usize,
    question: &QuizQuestion,
    chosen: Option<usize>,
    callbacks: &PostPassCallbacks,
) -> gpui_kit::Div {
    let mut card = div()
        .flex()
        .flex_col()
        .gap_1()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(theme::surface0())
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(pill(layer_label(question.layer), theme::mauve()))
                .when(question.length_warning, |row| {
                    row.child(pill("option lengths may give it away", theme::overlay()))
                }),
        )
        .child(
            div()
                .pt_1()
                .text_size(px(12.5))
                .text_color(theme::text())
                .child(question.question.clone()),
        );

    for (oi, option) in question.options.iter().enumerate() {
        let correct = oi == question.correct_index;
        let picked = chosen == Some(oi);
        let (border, background) = match chosen {
            Some(_) if correct => (theme::green(), theme::green().opacity(0.12)),
            Some(_) if picked => (theme::red(), theme::red().opacity(0.12)),
            _ => (theme::surface1(), gpui_kit::transparent_black()),
        };
        let row = div()
            .id(SharedString::from(format!("guide-quiz-{qi}-{oi}")))
            .debug_selector(move || format!("guide-quiz-{qi}-{oi}"))
            .flex()
            .items_start()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(border)
            .bg(background)
            .text_size(px(12.))
            .child(
                div()
                    .flex_none()
                    .w(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::subtext())
                    .child(option_letter(oi).to_string()),
            )
            .child(div().flex_1().text_color(theme::subtext1()).child(option.clone()))
            .map(|row| {
                if chosen.is_some() {
                    row
                } else {
                    let on_answer = callbacks.on_answer_quiz.clone();
                    let id = question.id.clone();
                    row.cursor_pointer()
                        .hover(|style| style.bg(theme::surface0()))
                        .on_click(move |_, window, cx| on_answer(id.clone(), oi, window, cx))
                }
            });
        card = card.child(row);
        if chosen.is_some()
            && let Some(explanation) =
                question.explanations.get(oi).filter(|e| !e.trim().is_empty())
        {
            card = card.child(
                div()
                    .pl(px(30.))
                    .text_size(px(11.5))
                    .text_color(if correct || picked {
                        theme::subtext1()
                    } else {
                        theme::overlay()
                    })
                    .child(explanation.clone()),
            );
        }
    }

    if chosen.is_some() && !question.cite_path.is_empty() {
        let on_jump = callbacks.on_jump_file.clone();
        let (path, line) = (question.cite_path.clone(), question.cite_line);
        card = card.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .pt_1()
                .child(
                    div()
                        .id(SharedString::from(format!("guide-quiz-cite-{qi}")))
                        .debug_selector(move || format!("guide-quiz-cite-{qi}"))
                        .cursor_pointer()
                        .text_size(px(11.5))
                        .text_color(theme::link())
                        .hover(|style| style.underline())
                        .child(format!("Inspect {} →", location_label(&path, line)))
                        .on_click(move |_, window, cx| {
                            on_jump(path.clone(), jump_line(line), window, cx)
                        }),
                )
                .when(!question.grounded, |row| row.child(pill("ungrounded", theme::overlay()))),
        );
    }
    card
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(id: &str, correct: usize, hunk: Option<&str>) -> QuizQuestion {
        QuizQuestion {
            id: id.to_owned(),
            options: vec!["a".into(), "b".into(), "c".into()],
            correct_index: correct,
            hunk_hash: hunk.map(str::to_owned),
            ..QuizQuestion::default()
        }
    }

    #[test]
    fn a_guide_is_stale_only_against_a_known_different_head() {
        let guide = ReviewGuideV1 { head_oid: "abc".into(), ..ReviewGuideV1::default() };
        assert!(!is_stale(&guide, ""));
        assert!(!is_stale(&guide, "abc"));
        assert!(is_stale(&guide, "def"));
    }

    #[test]
    fn address_critique_tooltip_explains_when_disabled() {
        assert!(address_critique_tooltip("Claude", None).contains("Starts a new Claude session"));
        assert!(
            address_critique_tooltip("Claude", Some(AddressDisabledReason::NotCheckedOut))
                .contains("Check out the pull request")
        );
        let behind =
            address_critique_tooltip("Claude", Some(AddressDisabledReason::CheckoutBehind));
        assert!(
            behind.contains("behind the pull request") && behind.contains("update"),
            "{behind}"
        );
    }

    #[test]
    fn depth_decides_which_background_and_cards_show() {
        assert_eq!(background_visibility(BriefDepth::Brief, false), (false, false));
        assert_eq!(background_visibility(BriefDepth::Standard, false), (true, false));
        assert_eq!(background_visibility(BriefDepth::Standard, true), (true, false));
        assert_eq!(background_visibility(BriefDepth::Deep, false), (true, true));
        assert_eq!(background_visibility(BriefDepth::Deep, true), (true, true));
        assert!(!shows_if_this_breaks(BriefDepth::Brief));
        assert!(shows_if_this_breaks(BriefDepth::Standard));
        assert!(shows_if_this_breaks(BriefDepth::Deep));
        assert!(!shows_chapter_roadmap(BriefDepth::Brief));
        assert!(!shows_chapter_roadmap(BriefDepth::Standard));
        assert!(shows_chapter_roadmap(BriefDepth::Deep));
    }

    #[test]
    fn interdiff_only_keeps_the_questions_on_changed_hunks() {
        let quiz = vec![
            question("q1", 0, Some("h1")),
            question("q2", 1, Some("h2")),
            question("q3", 2, None),
        ];
        let changed: HashSet<String> = ["h2".to_owned()].into();
        let mut progress = QuizProgress::default();

        let ids = |qs: Vec<&QuizQuestion>| qs.iter().map(|q| q.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(visible_questions(&quiz, &progress, &changed)), ["q1", "q2", "q3"]);
        progress.interdiff_only = true;
        assert_eq!(ids(visible_questions(&quiz, &progress, &changed)), ["q2"]);
        // Nothing known to have changed: everything is asked.
        assert_eq!(ids(visible_questions(&quiz, &progress, &HashSet::new())), ["q1", "q2", "q3"]);
    }

    #[test]
    fn the_score_counts_only_the_questions_asked() {
        let quiz = [question("q1", 0, Some("h1")), question("q2", 1, Some("h2"))];
        let mut progress = QuizProgress::default();
        let all: Vec<_> = quiz.iter().collect();
        assert_eq!(quiz_score(&all, &progress), QuizScore { correct: 0, answered: 0, total: 2 });
        assert!(!quiz_score(&all, &progress).complete());

        progress.answers.insert("q1".into(), 0);
        progress.answers.insert("q2".into(), 2);
        let score = quiz_score(&all, &progress);
        assert_eq!(score, QuizScore { correct: 1, answered: 2, total: 2 });
        assert!(score.complete());

        let only_second = vec![&quiz[1]];
        assert_eq!(
            quiz_score(&only_second, &progress),
            QuizScore { correct: 0, answered: 1, total: 1 }
        );
        assert!(!quiz_score(&[], &progress).complete());
    }

    #[test]
    fn critique_is_ranked_by_severity_keeping_the_agents_order() {
        let finding = |title: &str, severity| CritiqueFinding {
            title: title.into(),
            severity,
            ..CritiqueFinding::default()
        };
        let findings = vec![
            finding("low", CritiqueSeverity::Low),
            finding("high-1", CritiqueSeverity::High),
            finding("medium", CritiqueSeverity::Medium),
            finding("high-2", CritiqueSeverity::High),
        ];
        let titles: Vec<_> = ranked_critique(&findings).iter().map(|f| f.title.as_str()).collect();
        assert_eq!(titles, ["high-1", "high-2", "medium", "low"]);
    }

    #[test]
    fn labels() {
        assert_eq!(option_letter(0), 'A');
        assert_eq!(option_letter(3), 'D');
        assert_eq!(option_letter(26), '?');
        assert_eq!(location_label("src/a.rs", 12), "src/a.rs:12");
        assert_eq!(location_label("src/a.rs", 0), "src/a.rs");
        assert_eq!(file_chip_tooltip_parts("src/a.rs", 12, true), ("src/a.rs:12".into(), None));
        assert_eq!(file_chip_tooltip_parts("src/a.rs", 0, true), ("src/a.rs".into(), None));
        assert_eq!(
            file_chip_tooltip_parts("src/a.rs", 12, false),
            ("src/a.rs:12".into(), Some(UNGROUNDED_ANCHOR_NOTE))
        );
        assert_eq!(
            file_chip_tooltip_parts("missing.rs\n\ntail.rs", 17, false),
            ("missing.rs  tail.rs:17".into(), Some(UNGROUNDED_ANCHOR_NOTE))
        );
        assert_eq!(fit_tooltip_location("src/a.rs:12", 50), "src/a.rs:12");
        let giant = format!("src/{}target.rs:2109", "nested/".repeat(500));
        let fitted = fit_tooltip_location(&giant, 60);
        assert!(fitted.starts_with("src/"), "{fitted}");
        assert!(fitted.contains('…'), "{fitted}");
        assert!(fitted.ends_with("target.rs:2109"), "{fitted}");
        assert!(fitted.chars().map(char_display_units).sum::<usize>() <= 60, "{fitted}");
        let cjk = format!("src/{}/end.rs:9", "漢".repeat(100));
        let fitted_cjk = fit_tooltip_location(&cjk, 40);
        assert!(fitted_cjk.ends_with("/end.rs:9"), "{fitted_cjk}");
        assert!(fitted_cjk.chars().map(char_display_units).sum::<usize>() <= 40, "{fitted_cjk}");
        assert_eq!(jump_line(0), None);
        assert_eq!(jump_line(4), Some(4));
    }

    #[test]
    fn the_verification_pill_mentions_only_what_there_is() {
        let clean = VerificationSummary { grounded_claims: 5, ..VerificationSummary::default() };
        assert_eq!(
            verification_parts(&clean),
            vec![("5 grounded".to_owned(), VerificationTone::Good)]
        );
        let messy = VerificationSummary {
            grounded_claims: 3,
            ungrounded_claims: 2,
            unplaced_hunks_added: 4,
            rejected_quotes: 1,
        };
        let texts: Vec<_> = verification_parts(&messy).into_iter().map(|(text, _)| text).collect();
        assert_eq!(texts, ["3 grounded", "· 2 ungrounded", "+4 unplaced"]);
    }

    #[test]
    fn diagram_zoom_steps_labels_and_viewport_heights() {
        let mut z = DiagramZoom::default();
        assert_eq!(z, DiagramZoom::Scale(1.0));
        assert_eq!(z.label(), "100%");
        assert_eq!(z.step_in_from(None), Some(DiagramZoom::Scale(1.25)));
        assert_eq!(z.step_out_from(None), Some(DiagramZoom::Scale(0.75)));

        while let Some(next) = z.step_in_from(None) {
            z = next;
        }
        assert_eq!(z, DiagramZoom::Scale(DiagramZoom::MAX_SCALE));
        assert_eq!(z.step_in_from(None), None);

        while let Some(next) = z.step_out_from(None) {
            z = next;
        }
        assert_eq!(z, DiagramZoom::Scale(DiagramZoom::MIN_SCALE));
        assert_eq!(z.step_out_from(None), None);

        // Fit steps strictly up/down relative to the actual fitted scale.
        assert_eq!(DiagramZoom::Fit.label(), "Fit");
        assert_eq!(DiagramZoom::Fit.step_out_from(None), None);
        assert_eq!(DiagramZoom::Fit.step_out_from(Some(0.25)), None);
        assert_eq!(DiagramZoom::Fit.step_in_from(Some(0.25)), Some(DiagramZoom::Scale(0.5)));
        assert_eq!(DiagramZoom::Fit.step_out_from(Some(0.5)), Some(DiagramZoom::Scale(0.25)));
        assert_eq!(DiagramZoom::Fit.step_in_from(Some(0.5)), Some(DiagramZoom::Scale(0.75)));
        assert_eq!(DiagramZoom::Fit.step_out_from(Some(1.0)), Some(DiagramZoom::Scale(0.75)));
        assert_eq!(DiagramZoom::Fit.step_in_from(Some(1.0)), Some(DiagramZoom::Scale(1.25)));

        assert_eq!(diagram_viewport_height(320., DiagramZoom::Scale(1.0), false), 320.);
        assert_eq!(diagram_viewport_height(700., DiagramZoom::Scale(1.0), false), 560.);
        assert_eq!(diagram_viewport_height(700., DiagramZoom::Scale(1.0), true), 700.);
        assert_eq!(diagram_viewport_height(700., DiagramZoom::Scale(2.0), true), 1100.);
        assert_eq!(diagram_viewport_height(700., DiagramZoom::Fit, true), 560.);
    }
}
