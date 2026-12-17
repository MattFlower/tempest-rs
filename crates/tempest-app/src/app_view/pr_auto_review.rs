//! Pure state types for PR Auto-Review held on `AppCore` and `AppView`.
//! Kept as a leaf module (no `super::` imports) so it never joins the
//! `app_view` dependency cycle.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gpui_kit::Entity;
use gpui_kit::component::input::InputState;
use tempest_core::pr_auto_review::{
    AutoReviewPrKey, AutoReviewPrRecord, AutoReviewRequestMode, AutoReviewTrigger, Eligibility,
};
use tempest_pr_review::pr_review_view::InProgressReviewInfo;

/// One active or queued PR auto-review task in flight.
pub(super) struct InProgressRun {
    pub info: InProgressReviewInfo,
    pub cancel: Arc<AtomicBool>,
    pub seq: u64,
    /// `true` once a concurrency slot has been acquired and the background task
    /// has been spawned; `false` while waiting in `pending_queue`.
    pub active: bool,
    /// Head SHA that this run actually fetched/targeted (updated live as soon
    /// as PR details are fetched so cancelling always suppresses the real head).
    pub head_oid: Arc<Mutex<Option<String>>>,
}

/// Parameters for a PR review waiting in the FIFO concurrency queue until a
/// slot opens.
pub(super) struct QueuedAutoReview {
    pub key: AutoReviewPrKey,
    pub owner: String,
    pub repo: String,
    pub number: u64,
    pub trigger: AutoReviewTrigger,
    pub mode: AutoReviewRequestMode,
    pub expected_head_oid: Option<String>,
    pub viewer_login_hint: Option<String>,
    pub seq: u64,
}

/// Process-wide PR Auto-Review state held by `AppCore`.
#[derive(Default)]
pub(super) struct PrAutoReviewState {
    pub records: HashMap<AutoReviewPrKey, AutoReviewPrRecord>,
    pub records_loaded: bool,
    pub in_progress: HashMap<AutoReviewPrKey, InProgressRun>,
    pub pending_queue: VecDeque<QueuedAutoReview>,
    pub next_run_seq: u64,
    pub eligibility: HashMap<AutoReviewPrKey, Eligibility>,
    pub last_errors: HashMap<AutoReviewPrKey, String>,
    pub last_post_errors: HashMap<AutoReviewPrKey, String>,
    pub last_poll_error: Option<String>,
    pub posting: HashSet<AutoReviewPrKey>,
    /// Tracks `(head_oid, first_seen_at_ms)` when Tempest observes a PR head SHA
    /// change during this session so cooldown respects newly pushed commits.
    pub head_seen_at: HashMap<AutoReviewPrKey, (String, u64)>,
    /// Head SHAs where a review (automatic or manual) was explicitly cancelled by
    /// the user so polling will not automatically restart it until a new commit
    /// is pushed or the user triggers another manual review.
    pub cancelled_heads: HashMap<AutoReviewPrKey, String>,
    /// Backoff deadline per PR `(head_oid, retry_after)` after an automatic
    /// review failure so a failing PR never starves the automatic review slot.
    pub auto_retry_after: HashMap<AutoReviewPrKey, (String, Instant)>,
    /// Monotonic save sequence per PR so out-of-order background disk writes
    /// cannot overwrite a newer record state with a stale snapshot.
    pub record_save_seq: HashMap<AutoReviewPrKey, u64>,
    pub record_written_seq: Arc<Mutex<HashMap<AutoReviewPrKey, u64>>>,
    pub last_poll: Option<Instant>,
    pub polling: bool,
    pub poll_due_now: bool,
}

/// Settings page input states for editing the block list and allow list.
pub(super) struct PrAutoReviewSettingsInputs {
    pub block_input: Entity<InputState>,
    pub allow_input: Entity<InputState>,
    pub error: Option<String>,
}
