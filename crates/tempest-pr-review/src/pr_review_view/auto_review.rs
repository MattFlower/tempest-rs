//! Data structures and per-view UI state for the PR Auto-Review tab inside
//! `PrReviewView`. Kept as a leaf module (no `super::` imports) to avoid
//! dependency cycles with `pr_review_view.rs`.

use std::collections::{HashMap, HashSet};

use gpui_kit::component::input::TextareaState;
use gpui_kit::{AppContext as _, Context, Entity, ScrollHandle, Window};
use tempest_core::config::PrAutoReviewConfig;
use tempest_core::pr_auto_review::{
    AutoReviewPrKey, AutoReviewPrRecord, AutoReviewRequestMode, AutoReviewTrigger, Eligibility,
};

/// Live metadata about an auto-review currently running in the background.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InProgressReviewInfo {
    pub pr_title: String,
    pub mode: AutoReviewRequestMode,
    pub trigger: AutoReviewTrigger,
    pub started_at_ms: u64,
    pub stage: String,
}

/// Process-wide PR Auto-Review state pushed from `AppCore` to open `PrReviewView`s.
#[derive(Clone, Debug, Default)]
pub struct PrAutoReviewSnapshot {
    pub config: PrAutoReviewConfig,
    pub records: HashMap<AutoReviewPrKey, AutoReviewPrRecord>,
    pub in_progress: HashMap<AutoReviewPrKey, InProgressReviewInfo>,
    pub eligibility: HashMap<AutoReviewPrKey, Eligibility>,
    pub head_seen_at: HashMap<AutoReviewPrKey, (String, u64)>,
    pub last_errors: HashMap<AutoReviewPrKey, String>,
    pub last_post_errors: HashMap<AutoReviewPrKey, String>,
    pub posting: HashSet<AutoReviewPrKey>,
    pub last_poll_error: Option<String>,
}

pub(super) type RunTarget = (AutoReviewPrKey, String);
pub(super) type SelectionSignature = Vec<(String, bool, bool)>;

/// Per-view UI state for the Auto-Review tab inside `PrReviewView`.
pub(super) struct AutoReviewPanelState {
    pub snapshot: PrAutoReviewSnapshot,
    pub scroll: ScrollHandle,
    /// Selected run ID per PR (defaults to latest run when absent).
    pub selected_run: HashMap<AutoReviewPrKey, String>,
    /// Inline comment editor currently open per PR: `(run_id, finding_id, textarea)`.
    /// Keyed by PR so switching pull requests never silently discards an unfinished edit.
    pub editing_comment: HashMap<AutoReviewPrKey, (String, String, Entity<TextareaState>)>,
    /// Editable overall summary box at the bottom of the Auto-Review tab.
    pub summary_input: Entity<TextareaState>,
    /// Which `(pr_key, run_id)` `summary_input` was last synced from.
    pub summary_synced_for: Option<(AutoReviewPrKey, String)>,
    /// Preserved user-edited summary drafts keyed by `(pr_key, run_id)`.
    pub summary_drafts: HashMap<RunTarget, String>,
    /// Last auto-generated summary text for `(pr_key, run_id)` so selection changes
    /// can refresh unmodified summaries without overwriting user edits.
    pub summary_auto_text: HashMap<RunTarget, String>,
    /// Last `(finding_id, selected, posted)` signature applied to `(pr_key, run_id)`.
    pub summary_selection_sig: HashMap<RunTarget, SelectionSignature>,
    /// Whether the secondary follow-ups & withheld notes section is expanded.
    pub show_notes: bool,
}

impl AutoReviewPanelState {
    pub fn new<V: 'static>(window: &mut Window, cx: &mut Context<V>) -> Self {
        let summary_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Optional overall review summary posted with selected comments…")
                .rows(2)
        });
        Self {
            snapshot: PrAutoReviewSnapshot::default(),
            scroll: ScrollHandle::new(),
            selected_run: HashMap::new(),
            editing_comment: HashMap::new(),
            summary_input,
            summary_synced_for: None,
            summary_drafts: HashMap::new(),
            summary_auto_text: HashMap::new(),
            summary_selection_sig: HashMap::new(),
            show_notes: false,
        }
    }
}
