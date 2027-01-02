//! Keeping up with pull requests: noticing newly opened pull requests across
//! all worktrees (in the background as well as the selected one), keeping their
//! statuses fresh, and acting for watched ones (auto-fix, merge when ready,
//! auto-archive) regardless of focus or Session panel visibility.
//!
//! The pull requests the panel shows for the selected worktree are asked
//! about every [`SELECTED_EVERY`] while it is open; watched ones elsewhere
//! every [`WATCHED_EVERY`]. Newly discovered pull requests in background
//! worktrees are asked about at once so PR defaults (such as auto-fix) take
//! effect without waiting for focus. Those behind "Show more", and unwatched
//! ones known to be merged or closed, are asked about once. Each ask runs `gh`
//! on a background thread, and so do transcript scans and every read and write
//! of `pr-watch.json`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::{Context, Window};
use tempest_control::service::{Caller, Control};
use tempest_control::types::SendMessageParams;
use tempest_core::attention::Activity;
use tempest_core::config::PrDefaultsConfig;
use tempest_core::hosts;
use tempest_core::pr::detail::{self, BranchPr, OpenBranchPrs, PrState};
use tempest_core::pr::review::{self, Detail, DetailState, Mergeable, PushTarget};
use tempest_core::pr::watch::{self, Action, Delivery, Feedback, Watch, WatchStore};
use tempest_core::pr::{self, host as pr_host};
use tempest_core::session_state::OpenPrState;
use tempest_core::time::{iso8601, now_ms};
use tempest_core::types::{AgentKind, PaneTabKind, VcsType};
use tempest_core::worktree::{ArchiveScript, NotArchived, UnsavedWork, WouldLose};
use tempest_history::insights::service::{
    AgentKind as InsightsAgentKind, Request as InsightsRequest,
};

use super::AppView;
use super::core::{AppCore, NoticeActionKind};
use super::host_repos::BoundHcRunner;
use super::pr::gh_cwd_here;
use crate::session_panel::{PRS_SHOWN, WatchOption};

/// How often the loop looks at what is due.
const TICK: Duration = Duration::from_secs(5);
/// The selected worktree's pull requests, while the panel shows them.
const SELECTED_EVERY: Duration = Duration::from_secs(20);
/// Watched pull requests anywhere else (unfocused worktrees, closed panel, etc.).
const WATCHED_EVERY: Duration = Duration::from_secs(30);
/// Fast retry interval when an open pull request's mergeability is `Unknown`
/// (right after our REST probe wakes GitHub's background calculation worker).
const UNKNOWN_MERGEABLE_EVERY: Duration = Duration::from_secs(5);
/// Maximum consecutive fast `Unknown` retries before falling back to normal cadence.
const MAX_FAST_UNKNOWN_POLLS: u32 = 4;
/// Backoff for pull requests `gh` could not read at the last ask.
const UNREADABLE_EVERY: Duration = Duration::from_secs(120);
/// How often background agent transcripts are scanned for newly opened PRs.
const TRANSCRIPT_SCAN_EVERY: Duration = Duration::from_secs(15);
/// How often repositories' open pull requests are matched against all worktree branches.
const BRANCH_SCAN_EVERY: Duration = Duration::from_secs(60);
/// Low-frequency refresh for unwatched background PRs currently cached as open
/// (for example in truncated >500-PR repositories or linked fork PRs) so merged
/// or closed PRs never stay stuck open in the sidebar indefinitely.
const BACKGROUND_OPEN_EVERY: Duration = Duration::from_secs(180);
/// Minimum gap between turn-completion nudged PR discovery scans.
const MIN_DISCOVERY_NUDGE_GAP: Duration = Duration::from_secs(10);
/// Merges tried at one head before giving up on it.
const MERGE_TRIES: u32 = 3;
/// Delivery attempts to inform a session of an auto-merge before giving up
/// (excluding `agent_needs_input`, which waits until the prompt is answered or
/// the agent exits).
const MERGE_NOTIFY_TRIES: u32 = 3;

/// Per-option watch mutations queued while `pr-watch.json` is still loading so
/// toggling one option or recording a manual receipt never clobbers other saved
/// flags from disk.
#[derive(Clone, Debug)]
pub(super) enum PreloadWatchOp {
    SetOption {
        option: WatchOption,
        on: bool,
        agent: Option<String>,
        worktree: Option<String>,
        now_iso: String,
    },
    StopWatching,
    Dismiss,
    RecordManualCheckRuns(Vec<String>),
}

#[derive(Clone, Debug)]
pub(super) enum PendingWatchOp {
    Pr { url: String, op: PreloadWatchOp },
    ForgetWorktree(String),
}

/// Whether a branch or bookmark, as it is shown, is the one named `name`. Jujutsu
/// marks a bookmark that has moved or is in conflict.
fn is_bookmark_named(shown: &str, name: &str) -> bool {
    shown.trim_end_matches(['*', '?']) == name
}

fn unbind_watch_from_worktree(watch: &mut Watch, path: &str) -> bool {
    if watch.worktree_path.as_deref() != Some(path) {
        return false;
    }
    watch.auto_fix = false;
    watch.auto_archive = false;
    watch.agent_id = None;
    watch.worktree_path = None;
    watch.auto_merged_head = None;
    watch.defaults_opted_out = true;
    true
}

fn apply_preload_watch_op(watch: &mut Watch, op: &PreloadWatchOp) {
    match op {
        PreloadWatchOp::SetOption { option, on, agent, worktree, now_iso } => {
            match option {
                WatchOption::AutoFix => {
                    if *on {
                        watch.enable_auto_fix(agent.clone(), now_iso.clone());
                    } else {
                        watch.auto_fix = false;
                    }
                }
                WatchOption::MergeWhenReady => {
                    watch.merge_when_ready = *on;
                    watch.merge_tried = None;
                    if *on {
                        if watch.agent_id.is_none() {
                            watch.agent_id = agent.clone();
                        }
                    } else {
                        watch.auto_merged_head = None;
                    }
                }
                WatchOption::AutoArchive => watch.auto_archive = *on,
            }
            if watch.worktree_path.is_none() {
                watch.worktree_path = worktree.clone();
            }
            if *on {
                watch.finished = false;
            } else {
                watch.defaults_opted_out = true;
            }
        }
        PreloadWatchOp::StopWatching => {
            watch.auto_fix = false;
            watch.merge_when_ready = false;
            watch.auto_archive = false;
            watch.auto_merged_head = None;
            watch.defaults_opted_out = true;
        }
        PreloadWatchOp::Dismiss => {
            watch.dismissed = true;
            watch.auto_fix = false;
            watch.merge_when_ready = false;
            watch.auto_archive = false;
            watch.auto_merged_head = None;
        }
        PreloadWatchOp::RecordManualCheckRuns(runs) => {
            watch.record_manual_check_runs(runs);
        }
    }
}

/// Target transport for an auto-merge session notification.
enum MergeNotifyTransport {
    TestPost {
        id: String,
        pinned: Option<MergeNotifyTarget>,
    },
    /// Pinned hosted terminal identity so `Control::send` verifies exact
    /// address, worktree, kind, host, instance, and creation timestamp rather
    /// than re-resolving by ID alone.
    Hosted(MergeNotifyTarget),
    /// Live local PTY terminal when Tempest is running without `herdr-core`
    /// (`TEMPEST_NO_DAEMON=1`).
    LocalPty {
        id: String,
        terminal: tempest_term::Terminal,
    },
}

impl MergeNotifyTransport {
    fn id(&self) -> &str {
        match self {
            Self::TestPost { id, .. } | Self::LocalPty { id, .. } => id,
            Self::Hosted(target) => &target.id,
        }
    }
}

/// Outcome of resolving a live agent target for an auto-merge notification.
enum MergeNotifyResolution {
    Ready(Box<MergeNotifyTransport>),
    /// Target availability is not yet authoritative (e.g., `herdr-core`'s
    /// startup terminal snapshot has not arrived yet, or the target SSH host
    /// has not reconnected with its machine identity yet). Keep the pending
    /// `auto_merged_head` and retry on a later poll.
    NotYetKnown,
    /// No live agent is reachable for this pull request.
    Unavailable,
}

/// Whether the exact sanitized auto-merge message has already been delivered
/// to `target`'s scoped inbox (preventing duplicate sends if Tempest exited
/// between `Control::send` and saving `pr-watch.json`).
fn auto_merge_already_in_inbox(
    paths: &tempest_core::config::Paths,
    target: &MergeNotifyTarget,
    message: &str,
) -> bool {
    let scope = tempest_control::InboxScope {
        agent_id: &target.id,
        worktree: target.expected_worktree.as_deref().unwrap_or(""),
        address: target.expected_address.as_deref().unwrap_or(""),
        machine_id: target.expected_machine_id.as_deref(),
        instance: target.expected_instance.as_deref(),
        created_ms: target.expected_created_ms.unwrap_or(0),
    };
    tempest_control::scoped_inbox_has_delivered_system_message(paths, &scope, message)
}

/// Pinned hosted target identity for [`AppCore::pin_hosted_target`].
#[derive(Clone, Debug, PartialEq, Eq)]
struct MergeNotifyTarget {
    id: String,
    expected_address: Option<String>,
    expected_worktree: Option<String>,
    expected_kind: Option<String>,
    expected_machine_target: Option<String>,
    expected_machine_id: Option<String>,
    expected_instance: Option<String>,
    expected_created_ms: Option<u64>,
}

/// Identifies an in-flight Auto-fix send against both the Auto-fix activation
/// that started it and the pull request's open lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TellToken {
    fix: u64,
    close: u64,
}

/// Whose a pull request taken for a worktree's own is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrStanding {
    Its,
    /// From a branch of the same name in another repository.
    Anothers,
    /// It looks like another's, but a session there may have opened it.
    NotYetKnown,
}

/// Whether an in-flight Auto-fix send still matches the current watch state
/// when its background delivery completes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TellStanding {
    /// Still on the same Auto-fix activation that initiated the send.
    same_activation: bool,
    /// Still on the same Auto-fix activation and not superseded by a PR
    /// close, merge, or finish.
    still_open: bool,
}

/// What is under way for pull requests, by address, so that a poll that
/// comes round again meanwhile does not start it twice.
#[derive(Default)]
pub(super) struct PrWork {
    /// Current auto-fix activation id per pull request, bumped whenever
    /// auto-fix is turned on/off, dismissed, stopped, or unbound so an
    /// in-flight delivery from an earlier activation cannot block or record
    /// on the current one.
    fix_generation: HashMap<String, u64>,
    next_fix_generation: u64,
    /// Incremented whenever a pull request closes, merges, or finishes so an
    /// in-flight send started beforehand cannot post trouble notices after
    /// closure, while still preserving delivered check receipts for the same
    /// Auto-fix activation.
    close_generation: HashMap<String, u64>,
    next_close_generation: u64,
    /// Pull requests with a tell currently in flight, mapped to the
    /// activation and close generations that initiated it.
    telling: HashMap<String, TellToken>,
    /// Pull requests with an auto-merge notification currently in flight.
    notifying_merged: HashSet<String>,
    /// Pull requests with a Tempest `gh pr merge` call currently in flight.
    merging: HashSet<String>,
    /// Consecutive non-prompt delivery failures while informing a session of an
    /// auto-merge.
    merge_notify_failures: HashMap<String, u32>,
    /// Agent terminal IDs that already failed delivery for an auto-merge
    /// notification because they exited or changed identity, so fallback skips
    /// them even before `self.hosted` refreshes.
    merge_notify_dead_agents: HashMap<String, HashSet<String>>,
    archiving: HashSet<String>,
    /// The head a merge failed at, and how many times.
    merge_failures: HashMap<String, (String, u32)>,
    archive_put_off: HashMap<String, PutOff>,
    /// What auto-fix last said it could not do, so that it is said once.
    pub(super) fix_trouble: HashMap<String, String>,
    /// `gh` could not read these at the last ask.
    unreadable: HashSet<String>,
    /// Pull requests with a poll currently in flight, mapped to the latest
    /// poll's sequence number. Periodic polls coalesce while an entry is
    /// present; superseding polls replace the sequence number so earlier
    /// in-flight responses (e.g. without feedback) are discarded.
    polling: HashMap<String, u64>,
    next_poll_seq: u64,
    /// `pr-watch.json` has been read: until then nothing is written.
    pub(super) loaded: bool,
    saving: bool,
    save_again: bool,
    /// Monotonic revision bumped on every `save_pr_watch` request.
    save_gen: u64,
    /// Waiters resolved once a `pr-watch.json` write covering their target
    /// revision has finished on disk (`true` = succeeded, `false` = I/O error).
    save_waiters: Vec<(u64, futures::channel::oneshot::Sender<bool>)>,
    /// Per-option mutations, worktree removals, and manual check-send receipts
    /// queued before `pr-watch.json` finishes its initial load; replayed in
    /// order onto the loaded store so untouched saved flags are preserved.
    pub(super) pending_ops: Vec<PendingWatchOp>,
    /// Active PR URLs whose watch option was turned on before `pr-watch.json`
    /// finished loading; polled only after disk receipts have been loaded and
    /// queued options replayed.
    pub(super) poll_after_load: HashSet<String>,
    /// The `(worktree_path, terminal_id)` of the agent whose transcript first
    /// revealed a pull request, so defaults target that exact agent even in a
    /// background or multi-agent worktree.
    pub(super) pr_origin_agent: HashMap<String, (String, String)>,
    /// PR URLs whose `watch.agent_id` was inferred automatically (without a
    /// known transcript origin yet) and may be refined once transcript
    /// discovery identifies the exact agent in the same worktree.
    auto_assigned_agent: HashSet<String>,
    /// The worktrees with a session whose transcript could not be read to its
    /// end, so that it may have opened more: `None` before the first were read.
    transcripts_behind: Option<HashSet<String>>,
    /// Per-host worktrees whose remote transcripts could not be read to EOF
    /// during the latest host transcript scan; absent until that host has been scanned.
    host_transcripts_behind: HashMap<String, HashSet<String>>,
    /// SSH machines with a host transcript scan currently in flight.
    host_transcripts_scanning: HashSet<String>,
    /// Host `(worktree_path, agent_kind, session_id)` triples whose transcript
    /// has been read to EOF at least once, so a newly started session is not
    /// cleared by an earlier idle scan before its transcript is checked.
    scanned_host_sessions: HashSet<(String, InsightsAgentKind, String)>,
    /// Whether a background local agent-transcript PR discovery scan is in flight.
    scanning_transcripts: bool,
    /// Number of background SSH-host agent-transcript PR discovery tasks in flight.
    scanning_host_transcripts: usize,
    /// When the last background transcript PR discovery scan started.
    last_transcript_scan: Option<Instant>,
    /// Inactive `(worktree_path, agent_kind, session_id)` triples already scanned
    /// once so historical closed sessions never thrash the insights LRU cache.
    scanned_inactive_sessions: HashSet<(String, InsightsAgentKind, String)>,
    /// Number of background branch-based PR discovery tasks currently in flight.
    scanning_branches: usize,
    /// When the last background branch-based PR discovery scan started.
    last_branch_scan: Option<Instant>,
    /// Consecutive polls that returned `Mergeable::Unknown` for an open/draft PR.
    unknown_mergeable_polls: HashMap<String, u32>,
    /// PR URLs for which `gh pr merge` succeeded (direct merge or merge-queue
    /// enqueue) and whose transition to `DetailState::Merged` is awaited before
    /// refreshing sibling open PRs in the same repository.
    pending_merge_confirm: HashSet<String>,
    /// PR URLs whose confirmed transition to `DetailState::Merged` has already
    /// triggered a sibling open-PR refresh.
    merged_siblings_polled: HashSet<String>,
    /// Remote branch names previously pushed by the worktree's current local
    /// branch before a push-mapping edit (cleared when the local branch changes).
    remapped_remote_names: HashMap<String, (String, HashSet<String>)>,
    /// Set when an agent finishes a turn in a worktree without a known open PR so
    /// the next tick discovers any newly opened PR promptly.
    nudge_discovery: bool,
    /// Cached canonical `owner/repo` names from GitHub for push targets whose
    /// fork may have been renamed while the local remote kept its old name.
    repo_slugs: RepoSlugCache,
}

/// How long a resolved repository name from GitHub stays fresh before being
/// re-checked on a mismatch.
const REPO_RESOLVE_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
struct RepoSlugCache {
    /// Settled canonical `owner/repo` names returned by GitHub.
    settled: HashMap<String, (String, Instant)>,
    /// Lookup failures (transient errors or inaccessible private repositories),
    /// retried after [`UNREADABLE_EVERY`].
    failed: HashMap<String, Instant>,
    /// Lower-case `owner/repo` slugs currently being looked up via `gh`.
    in_flight: HashSet<String>,
}

impl RepoSlugCache {
    fn canonical(&self, slug: &str) -> Option<&str> {
        let key = slug.to_ascii_lowercase();
        self.settled.get(&key).map(|(canon, _)| canon.as_str())
    }

    fn is_settled(&self, slug: &str) -> bool {
        let key = slug.to_ascii_lowercase();
        self.settled.get(&key).is_some_and(|(_, at)| at.elapsed() < REPO_RESOLVE_TTL)
    }

    fn needs_lookup(&self, key: &str) -> bool {
        if self.in_flight.contains(key) {
            return false;
        }
        if let Some((_, at)) = self.settled.get(key)
            && at.elapsed() < REPO_RESOLVE_TTL
        {
            return false;
        }
        if let Some(at) = self.failed.get(key)
            && at.elapsed() < UNREADABLE_EVERY
        {
            return false;
        }
        true
    }

    fn start_lookup(&mut self, slug: &str) -> bool {
        let key = slug.to_ascii_lowercase();
        if !self.needs_lookup(&key) {
            return false;
        }
        self.in_flight.insert(key)
    }

    fn finish_lookup(&mut self, slug: &str, result: review::RepoSlugResolution) {
        let key = slug.to_ascii_lowercase();
        self.in_flight.remove(&key);
        match result {
            review::RepoSlugResolution::Canonical(canon) => {
                self.failed.remove(&key);
                self.settled.insert(key, (canon, Instant::now()));
            }
            review::RepoSlugResolution::Unavailable => {
                self.failed.insert(key, Instant::now());
            }
        }
    }
}

/// An archive that was put off, to be tried at a later poll.
#[derive(Clone, Default)]
struct PutOff {
    /// Why it last was, so that it is said once.
    why: String,
    /// Whether it was begun and then stopped, which is tried again once.
    stopped: bool,
    /// `Skip` if the archive script had run by then.
    script: ArchiveScript,
}

impl PrWork {
    #[cfg(test)]
    pub(super) fn clear_discovery_nudge_for_test(&mut self) {
        self.nudge_discovery = false;
    }

    #[cfg(test)]
    pub(super) fn discovery_nudged(&self) -> bool {
        self.nudge_discovery
    }

    pub(super) fn forget_worktree(&mut self, path: &str) {
        self.pr_origin_agent.retain(|_, (wt, _)| wt != path);
        self.scanned_inactive_sessions.retain(|(wt, _, _)| wt != path);
        self.scanned_host_sessions.retain(|(wt, _, _)| wt != path);
        for behind in self.host_transcripts_behind.values_mut() {
            behind.remove(path);
        }
        self.remapped_remote_names.remove(path);
    }

    pub(super) fn note_pushed_branch_change(
        &mut self,
        worktree_path: &str,
        prev: &super::core::PushedBranch,
        next: &super::core::PushedBranch,
    ) {
        let prev_local = prev.name.as_deref().map(|n| n.trim_end_matches(['*', '?']));
        let next_local = next.name.as_deref().map(|n| n.trim_end_matches(['*', '?']));
        if prev_local != next_local {
            self.remapped_remote_names.remove(worktree_path);
            return;
        }
        let Some(local) = next_local else {
            self.remapped_remote_names.remove(worktree_path);
            return;
        };
        if let Some(old_remote) = prev.to.branch()
            && next.to.branch() != Some(old_remote)
        {
            let entry = self
                .remapped_remote_names
                .entry(worktree_path.to_owned())
                .or_insert_with(|| (local.to_owned(), HashSet::new()));
            if entry.0 != local {
                entry.0 = local.to_owned();
                entry.1.clear();
            }
            entry.1.insert(old_remote.to_owned());
        }
    }

    pub(super) fn rename_worktree(&mut self, old_path: &str, new_path: &str) {
        if let Some(remapped) = self.remapped_remote_names.remove(old_path) {
            self.remapped_remote_names.insert(new_path.to_owned(), remapped);
        }
        for (wt, _) in self.pr_origin_agent.values_mut() {
            if wt == old_path {
                *wt = new_path.to_owned();
            }
        }
        for pending in &mut self.pending_ops {
            match pending {
                PendingWatchOp::Pr { op: PreloadWatchOp::SetOption { worktree, .. }, .. }
                    if worktree.as_deref() == Some(old_path) =>
                {
                    *worktree = Some(new_path.to_owned());
                }
                PendingWatchOp::ForgetWorktree(path) if path == old_path => {
                    *path = new_path.to_owned();
                }
                _ => {}
            }
        }
        self.scanned_inactive_sessions.retain(|(wt, _, _)| wt != old_path);
        self.scanned_host_sessions.retain(|(wt, _, _)| wt != old_path);
    }

    pub(super) fn is_polling(&self, url: &str) -> bool {
        self.polling.contains_key(url)
    }

    fn start_poll(&mut self, url: &str) -> u64 {
        self.next_poll_seq += 1;
        let seq = self.next_poll_seq;
        self.polling.insert(url.to_owned(), seq);
        seq
    }

    /// Finish a poll if it is still the latest one for `url`. Returns `false`
    /// when a newer superseding poll has invalidated it.
    fn finish_poll(&mut self, url: &str, seq: u64) -> bool {
        if self.polling.get(url) != Some(&seq) {
            return false;
        }
        self.polling.remove(url);
        true
    }

    fn current_fix_generation(&self, url: &str) -> u64 {
        self.fix_generation.get(url).copied().unwrap_or(0)
    }

    fn current_close_generation(&self, url: &str) -> u64 {
        self.close_generation.get(url).copied().unwrap_or(0)
    }

    fn bump_fix_generation(&mut self, url: &str) -> u64 {
        self.next_fix_generation += 1;
        let generation = self.next_fix_generation;
        self.fix_generation.insert(url.to_owned(), generation);
        // Any in-flight tell belongs to the previous activation; clear it so
        // the new activation can deliver immediately.
        self.telling.remove(url);
        generation
    }

    fn bump_close_generation(&mut self, url: &str) -> u64 {
        self.next_close_generation += 1;
        let generation = self.next_close_generation;
        self.close_generation.insert(url.to_owned(), generation);
        self.telling.remove(url);
        generation
    }

    /// Claim the in-flight tell slot for `url` under its current auto-fix
    /// activation and open lifecycle. Returns `None` if a tell for the same
    /// token is already in flight.
    fn start_tell(&mut self, url: &str) -> Option<TellToken> {
        let token = TellToken {
            fix: self.current_fix_generation(url),
            close: self.current_close_generation(url),
        };
        if self.telling.get(url) == Some(&token) {
            return None;
        }
        self.telling.insert(url.to_owned(), token);
        Some(token)
    }

    /// Complete an in-flight tell for `url`, reporting whether it still
    /// belongs to the same Auto-fix activation and whether the pull request
    /// has not been closed, merged, or finished since it started.
    fn finish_tell(&mut self, url: &str, token: TellToken) -> TellStanding {
        if self.telling.get(url) == Some(&token) {
            self.telling.remove(url);
        }
        let same_activation = self.current_fix_generation(url) == token.fix;
        let still_open = same_activation && self.current_close_generation(url) == token.close;
        TellStanding { same_activation, still_open }
    }
}

/// Open pull requests discovered for a worktree's branch, together with the
/// branch name they were discovered on and when the scan completed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiscoveredBranchPrs {
    pub head: Option<String>,
    pub scanned_at: Instant,
    pub prs: Vec<BranchPr>,
    /// True when the PR was matched from a Tempest PR checkout (`tempest/pr-…`
    /// branch or jj review workspace) rather than a branch the user pushes to.
    pub is_review_checkout: bool,
}

/// An open pull request shown in the left sidebar for a worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SidebarPr {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub is_draft: bool,
}

struct DiscoveredBranchWorktree {
    worktree_path: String,
    vcs: VcsType,
    /// `Some(branch)` when on a branch/bookmark, `None` when confirmed detached
    /// HEAD or a jj change without a bookmark.
    head: Option<String>,
    /// The remote branch name looked up on GitHub for this worktree, when known.
    pushed_head: Option<String>,
    /// Snapshot of `PushTarget` used for this ordinary branch lookup, re-verified
    /// after GitHub responds so a push-mapping edit mid-lookup drops stale results.
    expected_push_target: Option<PushTarget>,
    prs: Vec<BranchPr>,
    is_review_checkout: bool,
    /// True when at least one repository lookup failed during this worktree's
    /// scan, so `prs` contains confirmed matches from surviving repositories
    /// and should be merged into (not replace) any previously cached PRs.
    partial: bool,
    /// Lowercase `owner/repo` slugs completely checked for this worktree when
    /// `!partial`, used to re-poll stale cross-repository PRs even in truncated
    /// repositories.
    checked_repos: Vec<String>,
    /// For Jujutsu PR checkout workspaces (which sit on bookmarkless `@`
    /// above the PR head commit, even if `@-` carries an untracked remote
    /// bookmark), the commit OID that `@` must still contain on re-verification.
    jj_review_head_oid: Option<String>,
}

/// Resolve an open PR by number for a PR checkout worktree, reusing `open`'s
/// `by_number` map when `slug` matches `open.owner_repo` and falling back to
/// `gh pr view` for non-origin remotes or truncated open-PR pages.
///
/// Returns `None` on transient `gh` errors so callers leave existing sidebar
/// state intact instead of clearing an active badge.
fn lookup_review_checkout_pr(
    tools: &pr::Tools,
    open: Option<&OpenBranchPrs>,
    slug: &str,
    number: u64,
    cwd: &std::path::Path,
) -> Option<Vec<BranchPr>> {
    if let Some(open) = open
        && open.owner_repo.eq_ignore_ascii_case(slug)
    {
        if let Some(pr) = open.by_number.get(&number) {
            return Some(vec![pr.clone()]);
        }
        if !open.truncated {
            return Some(Vec::new());
        }
    }
    match detail::open_branch_pr_by_number(tools, slug, number, cwd) {
        Ok(pr) => Some(pr.into_iter().collect()),
        Err(_) => None,
    }
}

/// The address a pull request is kept under, however it was written.
pub(super) fn pr_key(url: &str) -> String {
    review::canonical_pr_url(url).unwrap_or_else(|| url.to_owned())
}

/// Format a pull request key safely for display in notices and Settings.
/// Uses `owner/repo#number` when parseable; for other URLs with a scheme,
/// strips embedded URL credentials (`userinfo@`), query strings, and fragments
/// so secrets in a malformed watch key are never shown verbatim while
/// preserving scheme-less references such as `#42`.
pub(super) fn pr_ref_label(url: &str) -> String {
    if let Some((owner, repo, number)) = review::parse_pr_reference(url) {
        return format!("{owner}/{repo}#{number}");
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        let without_query = rest.split(['?', '#']).next().unwrap_or(rest);
        let (authority, path) = match without_query.find('/') {
            Some(ix) => (&without_query[..ix], &without_query[ix..]),
            None => (without_query, ""),
        };
        let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
        return format!("{scheme}://{host}{path}");
    }
    url.to_owned()
}

/// Whether `url` parses as a GitHub pull request reference for **View PR**.
pub(super) fn has_pr_reference(url: &str) -> bool {
    review::parse_pr_reference(url).is_some()
}

/// Shared process-wide claim key in `AppCore::pr_checks_sending` for both
/// manual check sends and PR Auto-fix check tells.
pub(super) fn check_send_lock_key(pr_key: &str, run_key: &str) -> String {
    format!("{pr_key}\0{run_key}")
}

/// All five supported coding agents extract pull requests strictly from
/// PR-creation tool calls and their results (never from free-form assistant
/// text mentions), so all five are scanned in the background.
fn background_transcript_agent_kind(kind: &str) -> Option<InsightsAgentKind> {
    match kind {
        "claude" => Some(InsightsAgentKind::Claude),
        "codex" => Some(InsightsAgentKind::Codex),
        "pi" => Some(InsightsAgentKind::Pi),
        "antigravity" => Some(InsightsAgentKind::Antigravity),
        "vibe" => Some(InsightsAgentKind::Vibe),
        _ => None,
    }
}

/// Whether an agent's session lists only pull requests it opened, as
/// [`background_transcript_agent_kind`] has it, and none it just mentioned.
pub(super) fn lists_only_opened_prs(kind: InsightsAgentKind) -> bool {
    matches!(
        kind,
        InsightsAgentKind::Claude
            | InsightsAgentKind::Codex
            | InsightsAgentKind::Pi
            | InsightsAgentKind::Antigravity
            | InsightsAgentKind::Vibe
    )
}

fn tab_background_transcript_agent_kind(kind: PaneTabKind) -> Option<InsightsAgentKind> {
    match kind {
        PaneTabKind::Claude => Some(InsightsAgentKind::Claude),
        PaneTabKind::Codex => Some(InsightsAgentKind::Codex),
        PaneTabKind::Pi => Some(InsightsAgentKind::Pi),
        PaneTabKind::Antigravity => Some(InsightsAgentKind::Antigravity),
        PaneTabKind::Vibe => Some(InsightsAgentKind::Vibe),
        _ => None,
    }
}

impl AppCore {
    pub(super) fn start_pr_watch(&mut self, cx: &mut Context<Self>) {
        let path = WatchStore::file(&self.paths);
        self.pr_watch = WatchStore::empty(path.clone());
        let task = cx.spawn(async move |this, cx| {
            let store = cx.background_executor().spawn(async move { WatchStore::load(path) }).await;
            let loaded = this.update(cx, |this, cx| {
                this.merge_loaded_pr_watch(store, cx);
                cx.notify();
            });
            if loaded.is_err() {
                return;
            }
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, |this, cx| this.tick_pr_watch(cx)).is_err() {
                    break;
                }
            }
        });
        self._tasks.push(task);
    }

    fn tick_pr_watch(&mut self, cx: &mut Context<Self>) {
        if self.pr_work.nudge_discovery {
            if !self.pr_work.scanning_transcripts
                && self
                    .pr_work
                    .last_transcript_scan
                    .is_none_or(|at| at.elapsed() >= MIN_DISCOVERY_NUDGE_GAP)
            {
                self.discover_session_prs(cx);
            }
            if self.pr_work.scanning_branches == 0
                && self
                    .pr_work
                    .last_branch_scan
                    .is_none_or(|at| at.elapsed() >= MIN_DISCOVERY_NUDGE_GAP)
            {
                self.pr_work.nudge_discovery = false;
                self.discover_branch_prs(cx);
            }
        }
        self.maybe_discover_session_prs(cx);
        self.maybe_discover_branch_prs(cx);
        self.poll_prs(cx);
    }

    /// Nudge background PR discovery when a new worktree appears (for example
    /// from the CLI or MCP `create_worktree --from-pr`).
    pub(super) fn nudge_branch_pr_discovery(&mut self) {
        self.pr_work.nudge_discovery = true;
    }

    /// Seed an open/draft PR immediately after checking out a PR into a new
    /// worktree so the left sidebar shows its indicator right away without
    /// storing a pushable `OpenPrState`.
    pub(super) fn record_review_checkout_pr(
        &mut self,
        worktree_path: &str,
        head: Option<String>,
        pr: BranchPr,
        cx: &mut Context<Self>,
    ) {
        let key = pr_key(&pr.url);
        if key.is_empty() {
            return;
        }
        self.discovered_branch_heads.insert(worktree_path.to_owned(), head.clone());
        self.discovered_branch_prs.insert(
            worktree_path.to_owned(),
            DiscoveredBranchPrs {
                head,
                scanned_at: Instant::now(),
                prs: vec![pr],
                is_review_checkout: true,
            },
        );
        if !self.pr_watch.get(&key).dismissed
            && (!self.pr_statuses.contains_key(&key) || self.pr_is_done(&key))
            && !self.pr_work.is_polling(&key)
        {
            self.poll_pr_or_queue(key, cx);
        }
    }

    fn has_review_checkout_pr(&self, url: &str) -> bool {
        let key = pr_key(url);
        self.discovered_branch_prs.values().any(|discovered| {
            discovered.is_review_checkout && discovered.prs.iter().any(|pr| pr_key(&pr.url) == key)
        })
    }

    /// Nudge background PR discovery when an agent finishes a turn in a worktree
    /// that does not yet have a known open pull request.
    pub(super) fn nudge_pr_discovery_for_worktree(&mut self, worktree: &str) {
        if worktree.is_empty() || !self.is_known_worktree(worktree) {
            return;
        }
        if self.worktree_pr_state(worktree).is_some_and(|known| !self.pr_is_done(&known.pr_url)) {
            return;
        }
        self.pr_work.nudge_discovery = true;
    }

    /// Merge `pr-watch.json` loaded from disk by replaying any per-option
    /// mutations and manual check-send receipts queued before disk load
    /// finished, so untouched saved flags are never overwritten.
    pub(super) fn merge_loaded_pr_watch(&mut self, mut store: WatchStore, cx: &mut Context<Self>) {
        let pending = std::mem::take(&mut self.pr_work.pending_ops);
        let had_pending = !pending.is_empty();
        for event in pending {
            match event {
                PendingWatchOp::Pr { url, op } => apply_preload_watch_op(store.entry(&url), &op),
                PendingWatchOp::ForgetWorktree(path) => {
                    for watch in store.prs.values_mut() {
                        unbind_watch_from_worktree(watch, &path);
                    }
                }
            }
        }
        self.pr_watch = store;
        self.pr_work.loaded = true;
        if had_pending || std::mem::take(&mut self.pr_work.save_again) {
            self.save_pr_watch(cx);
        }
        let defaults_on = self.config.pr_defaults.as_ref().is_some_and(PrDefaultsConfig::any_on);
        let pending_polls: Vec<String> = self.pr_work.poll_after_load.drain().collect();
        for url in pending_polls {
            let watch = self.pr_watch.prs.get(&url);
            let should_poll = watch.is_some_and(Watch::is_active)
                || self.pr_work.pending_merge_confirm.contains(&url)
                || (defaults_on && watch.is_none_or(Watch::is_receipt_only));
            if should_poll {
                self.poll_pr(url, cx);
            }
        }
    }

    /// Poll `url` immediately if `pr-watch.json` has finished loading, or queue
    /// it to be polled right after the initial load completes.
    pub(super) fn poll_pr_or_queue(&mut self, url: String, cx: &mut Context<Self>) {
        let url = pr_key(&url);
        if self.pr_watch.get(&url).dismissed {
            return;
        }
        if self.pr_work.loaded {
            self.poll_pr(url, cx);
        } else {
            self.pr_work.poll_after_load.insert(url);
        }
    }

    /// Clear ephemeral per-worktree PR discovery state (safe to call before an
    /// archive finishes). Persisted watch bindings are only unbound once removal
    /// succeeds via [`Self::unbind_pr_watches_for_worktree`].
    pub(super) fn forget_pr_worktree_state(&mut self, path: &str) {
        self.panel_prs.remove(path);
        self.discovered_pr_states.remove(path);
        self.discovered_branch_prs.remove(path);
        self.discovered_branch_heads.remove(path);
        self.pushed_branches.remove(path);
        self.pr_details.remove(path);
        self.pr_work.forget_worktree(path);
    }

    /// Unbind persisted worktree-scoped watches (`auto_fix`, `auto_archive`)
    /// after a local worktree or SSH host folder has actually been removed.
    /// `merge_when_ready` is preserved because merging on GitHub does not
    /// depend on the local worktree.
    pub(super) fn unbind_pr_watches_for_worktree(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.pr_work.loaded {
            self.pr_work.pending_ops.push(PendingWatchOp::ForgetWorktree(path.to_owned()));
        }
        let affected: Vec<String> = self
            .pr_watch
            .prs
            .iter_mut()
            .filter_map(|(url, watch)| unbind_watch_from_worktree(watch, path).then(|| url.clone()))
            .collect();
        self.watches_were_unbound(&affected, cx);
    }

    /// Stop what is under way for watches no longer bound to a worktree, and save
    /// them.
    fn watches_were_unbound(&mut self, affected: &[String], cx: &mut Context<Self>) {
        if affected.is_empty() {
            return;
        }
        for url in affected {
            self.pr_work.bump_fix_generation(url);
            self.pr_work.auto_assigned_agent.remove(url);
            self.pr_work.fix_trouble.remove(url);
            self.pr_work.archive_put_off.remove(url);
            self.pr_work.merge_notify_failures.remove(url);
            self.pr_work.merge_notify_dead_agents.remove(url);
            self.clear_pr_auto_fix_notice(url);
        }
        self.save_pr_watch(cx);
        cx.notify();
    }

    /// Whether `worktree_path` (on an SSH host) currently has any live or
    /// saved agent session whose transcript has not yet been read to EOF.
    fn has_unscanned_host_session(&self, worktree_path: &str) -> bool {
        for hosted in self.hosted.values() {
            if hosted.worktree != worktree_path {
                continue;
            }
            let Some(kind) = background_transcript_agent_kind(&hosted.kind) else {
                continue;
            };
            let Some(session_id) = hosted.session.as_ref() else {
                return true;
            };
            if !self.pr_work.scanned_host_sessions.contains(&(
                worktree_path.to_owned(),
                kind,
                session_id.clone(),
            )) {
                return true;
            }
        }
        for (wt, tree) in self.all_trees() {
            if wt != worktree_path {
                continue;
            }
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    let (Some(kind), Some(session_id)) =
                        (tab_background_transcript_agent_kind(tab.kind), tab.session_id.as_ref())
                    else {
                        continue;
                    };
                    if !self.pr_work.scanned_host_sessions.contains(&(
                        worktree_path.to_owned(),
                        kind,
                        session_id.clone(),
                    )) {
                        return true;
                    }
                }
            }
        }
        if !self.trees.contains_key(worktree_path)
            && let Some(state) = self.session.as_ref().and_then(|s| s.pane_state(worktree_path))
        {
            for tab in state.tabs() {
                let (Some(kind), Some(session_id)) =
                    (background_transcript_agent_kind(&tab.kind), tab.session_id.as_ref())
                else {
                    continue;
                };
                if !self.pr_work.scanned_host_sessions.contains(&(
                    worktree_path.to_owned(),
                    kind,
                    session_id.clone(),
                )) {
                    return true;
                }
            }
        }
        false
    }

    /// Whether `machine` is a connected bound SSH host with saved folders whose
    /// first host sidebar probe has not completed yet.
    fn host_branch_probe_pending(&self, machine: &str) -> bool {
        self.host_folders.of(machine).next().is_some()
            && self.machines.iter().any(|m| m.name == machine && m.is_connected())
            && self.bound_host_runner(machine).is_ok()
            && self.host_sidebar_applied_gen.get(machine).copied().unwrap_or(0) == 0
    }

    /// Whether a pull request taken for a worktree's own can be: not one from a
    /// branch of the same name in another repository than its branch is pushed to.
    /// One the user chose or a session there opened is, wherever that goes.
    fn pr_standing(&self, worktree_path: &str, key: &str, detail: &Detail) -> PrStanding {
        if self.live {
            if self.sidebar_info_applied_gen == 0 {
                return PrStanding::NotYetKnown;
            }
            if let Some((machine, _)) = hosts::parse_host_path(worktree_path)
                && self.host_branch_probe_pending(machine)
            {
                return PrStanding::NotYetKnown;
            }
        }
        let branch = self.pushed_branches.get(worktree_path);
        let has_its_name = branch.is_some_and(|branch| {
            let local_clean = branch.name.as_deref().map(|n| n.trim_end_matches(['*', '?']));
            local_clean.is_some_and(|name| is_bookmark_named(name, &detail.head_ref_name))
                || branch.to.branch() == Some(detail.head_ref_name.as_str())
                || local_clean.is_some_and(|local| {
                    self.pr_work.remapped_remote_names.get(worktree_path).is_some_and(
                        |(for_local, old_names)| {
                            for_local == local && old_names.contains(&detail.head_ref_name)
                        },
                    )
                })
        });
        let is_ruled_out = branch.is_some_and(|branch| {
            branch.to.rules_out_resolved(detail, |slug| self.pr_work.repo_slugs.canonical(slug))
        });
        let is_chosen = self
            .worktree_pr_state(worktree_path)
            .is_some_and(|saved| saved.linked && pr_key(&saved.pr_url) == key);
        let is_opened_there = self
            .panel_prs
            .get(worktree_path)
            .is_some_and(|urls| urls.iter().any(|listed| pr_key(listed) == key))
            || self
                .pr_work
                .pr_origin_agent
                .get(key)
                .is_some_and(|(worktree, _)| worktree == worktree_path);
        if !has_its_name || !is_ruled_out || is_chosen || is_opened_there {
            return PrStanding::Its;
        }
        if branch.is_some_and(|branch| {
            branch
                .to
                .renamed_fork_candidates(detail)
                .iter()
                .any(|slug| !self.pr_work.repo_slugs.is_settled(slug))
        }) {
            return PrStanding::NotYetKnown;
        }
        let behind = match hosts::parse_host_path(worktree_path) {
            Some((machine, _)) => {
                if self.pr_work.host_transcripts_scanning.contains(machine)
                    || self.has_unscanned_host_session(worktree_path)
                {
                    return PrStanding::NotYetKnown;
                }
                self.pr_work.host_transcripts_behind.get(machine)
            }
            None => self.pr_work.transcripts_behind.as_ref(),
        };
        match behind {
            Some(behind) if !behind.contains(worktree_path) => PrStanding::Anothers,
            _ => PrStanding::NotYetKnown,
        }
    }

    fn resolve_renamed_fork_candidates_for(
        &mut self,
        worktree_path: &str,
        detail: &Detail,
        cx: &mut Context<Self>,
    ) {
        let Some(candidates) = self
            .pushed_branches
            .get(worktree_path)
            .map(|branch| branch.to.renamed_fork_candidates(detail))
        else {
            return;
        };
        for slug in candidates {
            self.ensure_repo_slug_resolved(&slug, cx);
        }
    }

    fn ensure_repo_slug_resolved(&mut self, slug: &str, cx: &mut Context<Self>) {
        let Some(slug) = review::repo_key(slug) else {
            return;
        };
        if !self.pr_work.repo_slugs.start_lookup(&slug) {
            return;
        }
        let tools = self.pr_tools();
        cx.spawn(async move |this, cx| {
            let slug_for_bg = slug.clone();
            let result = cx
                .background_executor()
                .spawn(async move { review::resolve_repo_slug(&tools, &slug_for_bg) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pr_work.repo_slugs.finish_lookup(&slug, result);
                this.let_go_of_others_prs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Forget the pull requests that were taken for a worktree's own and are
    /// another repository's, and no longer tell its agent of their feedback,
    /// archive it for them or merge them.
    pub(super) fn let_go_of_others_prs(&mut self, cx: &mut Context<Self>) {
        // What is watched is read first, so that it is let go of as well.
        if !self.pr_work.loaded {
            return;
        }
        let known: Vec<String> = self
            .pushed_branches
            .iter()
            .filter(|(_, branch)| matches!(branch.to, PushTarget::Known { .. }))
            .map(|(path, _)| path.clone())
            .collect();
        let mut unbound = Vec::new();
        let mut dropped = Vec::new();
        let mut to_resolve: Vec<String> = Vec::new();
        for path in known {
            let mut note_candidates = |url: &str| {
                let key = pr_key(url);
                let Some(detail) =
                    self.pr_statuses.get(&key).and_then(|(_, detail)| detail.as_ref())
                else {
                    return;
                };
                if self.pr_standing(&path, &key, detail) == PrStanding::NotYetKnown
                    && let Some(branch) = self.pushed_branches.get(&path)
                {
                    for slug in branch.to.renamed_fork_candidates(detail) {
                        if !to_resolve.contains(&slug) {
                            to_resolve.push(slug);
                        }
                    }
                }
            };
            let is_anothers = |url: &str| {
                let key = pr_key(url);
                let detail = self.pr_statuses.get(&key).and_then(|(_, detail)| detail.as_ref());
                detail.is_some_and(|detail| {
                    self.pr_standing(&path, &key, detail) == PrStanding::Anothers
                })
            };
            let watched_urls: Vec<String> = self
                .pr_watch
                .prs
                .iter()
                .filter(|(_, watch)| watch.worktree_path.as_deref() == Some(path.as_str()))
                .map(|(url, _)| url.clone())
                .collect();
            for url in &watched_urls {
                note_candidates(url);
            }
            let watched: Vec<String> =
                watched_urls.into_iter().filter(|url| is_anothers(url)).collect();
            let listed_urls: Vec<String> = self
                .discovered_branch_prs
                .get(&path)
                .filter(|discovered| !discovered.is_review_checkout)
                .map(|discovered| discovered.prs.iter().map(|pr| pr.url.clone()).collect())
                .unwrap_or_default();
            for url in &listed_urls {
                note_candidates(url);
            }
            let listed: Vec<String> =
                listed_urls.into_iter().filter(|url| is_anothers(url)).collect();
            let saved = self.worktree_pr_state(&path).filter(|saved| !saved.linked);
            let saved = saved.map(|saved| pr_key(&saved.pr_url));
            if let Some(key) = saved {
                note_candidates(&key);
                if is_anothers(&key) {
                    self.discovered_pr_states.remove(&path);
                    if let Some(session) = &mut self.session {
                        session.save_pr_state(&path, None);
                    }
                    self.pr_details.remove(&path);
                    self.schedule_save(cx);
                    cx.notify();
                    dropped.push(key);
                } else if !self.pr_work.is_polling(&key)
                    && self.pr_statuses.get(&key).is_none_or(|(asked, detail)| {
                        detail.is_none() && asked.elapsed() >= UNREADABLE_EVERY
                    })
                {
                    // Also one left out of the list, which is not asked about.
                    self.poll_pr(key, cx);
                }
            }
            if !listed.is_empty()
                && let Some(discovered) = self.discovered_branch_prs.get_mut(&path)
            {
                discovered.prs.retain(|pr| !listed.contains(&pr.url));
                if discovered.prs.is_empty() {
                    self.discovered_branch_prs.remove(&path);
                }
                cx.notify();
                dropped.extend(listed.iter().map(|url| pr_key(url)));
            }
            for url in watched {
                if let Some(watch) = self.pr_watch.prs.get_mut(&url)
                    && unbind_watch_from_worktree(watch, &path)
                {
                    // Unlike for a removed worktree: it was taken for the user's
                    // work, and is no longer shown there to turn it off.
                    watch.merge_when_ready = false;
                    unbound.push(url);
                }
            }
        }
        // One watched for no worktree in particular is not merged either.
        for key in dropped {
            let detail = self.pr_statuses.get(&key).and_then(|(_, detail)| detail.as_ref());
            if self.pr_worktree_path_for_detail(&key, detail).is_some() {
                continue;
            }
            let watch = self.pr_watch.entry(&key);
            if watch.worktree_path.is_none() && (watch.merge_when_ready || !watch.let_go) {
                watch.merge_when_ready = false;
                watch.auto_merged_head = None;
                watch.let_go = true;
                // What Auto-fix has under way stays as it is.
                self.save_pr_watch(cx);
                cx.notify();
            }
        }
        self.watches_were_unbound(&unbound, cx);
        for slug in to_resolve {
            self.ensure_repo_slug_resolved(&slug, cx);
        }
    }

    /// Turn off Auto-fix for `url` (using the exact `WatchStore` key so
    /// non-canonical stored keys never mutate a sibling entry), persisting the
    /// change and dismissing any Auto-fix trouble notice for it.
    pub(super) fn disable_pr_auto_fix(&mut self, url: &str, cx: &mut Context<Self>) {
        let url = WatchStore::store_key(url);
        self.pr_work.bump_fix_generation(&url);
        self.pr_work.auto_assigned_agent.remove(&url);
        self.pr_work.fix_trouble.remove(&url);
        let op = PreloadWatchOp::SetOption {
            option: WatchOption::AutoFix,
            on: false,
            agent: None,
            worktree: None,
            now_iso: iso8601(now_ms()),
        };
        if !self.pr_work.loaded {
            self.pr_work.pending_ops.push(PendingWatchOp::Pr { url: url.clone(), op: op.clone() });
        }
        apply_preload_watch_op(self.pr_watch.entry(&url), &op);
        self.clear_pr_auto_fix_notice(&url);
        self.save_pr_watch(cx);
        cx.notify();
    }

    /// Turn off all watch options (`auto_fix`, `merge_when_ready`,
    /// `auto_archive`) for `url` (using the exact `WatchStore` key) without
    /// hiding the pull request from the Session panel.
    pub(super) fn stop_watching_pr(&mut self, url: &str, cx: &mut Context<Self>) {
        let url = WatchStore::store_key(url);
        self.pr_work.bump_fix_generation(&url);
        self.pr_work.auto_assigned_agent.remove(&url);
        self.pr_work.fix_trouble.remove(&url);
        self.pr_work.archive_put_off.remove(&url);
        self.pr_work.merge_failures.remove(&url);
        self.pr_work.merge_notify_failures.remove(&url);
        self.pr_work.merge_notify_dead_agents.remove(&url);
        let op = PreloadWatchOp::StopWatching;
        if !self.pr_work.loaded {
            self.pr_work.pending_ops.push(PendingWatchOp::Pr { url: url.clone(), op: op.clone() });
        }
        apply_preload_watch_op(self.pr_watch.entry(&url), &op);
        self.clear_pr_auto_fix_notice(&url);
        self.save_pr_watch(cx);
        cx.notify();
    }

    /// Human-readable pull request label for notices and Settings rows
    /// (`owner/repo#123` plus the worktree display name when known).
    pub(super) fn pr_display_label(&self, url: &str, worktree_path: Option<&str>) -> String {
        let pr_ref = pr_ref_label(url);
        match worktree_path.and_then(|path| self.worktree_display_name(path)) {
            Some(name) => format!("{pr_ref} ({name})"),
            None => pr_ref,
        }
    }

    /// Migrate all per-worktree PR discovery state and persisted watch
    /// `worktree_path` bindings when a worktree is renamed.
    pub(super) fn rename_pr_watch_worktree(
        &mut self,
        old_path: &str,
        new_path: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(pr) = self.discovered_pr_states.remove(old_path) {
            self.discovered_pr_states.insert(new_path.to_owned(), pr);
        }
        if let Some(prs) = self.discovered_branch_prs.remove(old_path) {
            self.discovered_branch_prs.insert(new_path.to_owned(), prs);
        }
        if let Some(head) = self.discovered_branch_heads.remove(old_path) {
            self.discovered_branch_heads.insert(new_path.to_owned(), head);
        }
        if let Some(branch) = self.pushed_branches.remove(old_path) {
            self.pushed_branches.insert(new_path.to_owned(), branch);
        }
        if let Some(urls) = self.panel_prs.remove(old_path) {
            self.panel_prs.insert(new_path.to_owned(), urls);
        }
        if let Some(detail) = self.pr_details.remove(old_path) {
            self.pr_details.insert(new_path.to_owned(), detail);
        }
        self.pr_work.rename_worktree(old_path, new_path);
        let mut watch_changed = false;
        for watch in self.pr_watch.prs.values_mut() {
            if watch.worktree_path.as_deref() == Some(old_path) {
                watch.worktree_path = Some(new_path.to_owned());
                watch_changed = true;
            }
        }
        if watch_changed {
            self.save_pr_watch(cx);
        }
        if let Some(NoticeActionKind::PrAutoFix { worktree_path, .. }) = self.notice.action_mut()
            && worktree_path.as_deref() == Some(old_path)
        {
            *worktree_path = Some(new_path.to_owned());
            cx.notify();
        }
    }

    /// Merge newly discovered PR URLs from an agent session into `panel_prs`
    /// without dropping PRs opened by other agent tabs in the same worktree,
    /// record the originating agent terminal if known, and poll brand-new PRs
    /// immediately so background defaults (such as auto-fix) take effect
    /// without waiting for focus.
    pub(super) fn record_panel_prs(
        &mut self,
        worktree_path: &str,
        urls: &[String],
        origin_agent: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut changed = false;
        let mut newly_discovered = Vec::new();
        let mut refined_watch = false;
        // Insert new URLs at the front (preserving newest-first order) while
        // keeping any URLs discovered from other agent tabs in this worktree.
        let mut to_prepend = Vec::new();
        for raw in urls {
            let url = pr_key(raw);
            if url.is_empty() {
                continue;
            }
            if let Some(tid) = origin_agent {
                let replace = match self.pr_work.pr_origin_agent.get(&url) {
                    None => true,
                    Some((wt, existing_tid)) => {
                        wt == worktree_path
                            && existing_tid != tid
                            && !self.hosted.contains_key(existing_tid)
                            && self.hosted.contains_key(tid)
                    }
                };
                if replace {
                    self.pr_work
                        .pr_origin_agent
                        .insert(url.clone(), (worktree_path.to_owned(), tid.to_owned()));
                }
                // If branch discovery enabled defaults before transcript
                // discovery knew which agent in this worktree opened the PR,
                // refine the auto-assigned agent now without overriding an
                // explicit manual choice from the Session panel.
                let origin_live = self.host.is_none() || self.hosted.contains_key(tid);
                if origin_live
                    && self.pr_work.auto_assigned_agent.contains(&url)
                    && let Some(watch) = self.pr_watch.prs.get_mut(&url)
                    && (watch.auto_fix || watch.merge_when_ready)
                    && watch.worktree_path.as_deref() == Some(worktree_path)
                {
                    if watch.agent_id.as_deref() != Some(tid) {
                        watch.agent_id = Some(tid.to_owned());
                        refined_watch = true;
                        changed = true;
                    }
                    self.pr_work.auto_assigned_agent.remove(&url);
                }
            }
            let already_listed =
                self.panel_prs.get(worktree_path).is_some_and(|existing| existing.contains(&url));
            if !already_listed && !to_prepend.contains(&url) {
                to_prepend.push(url.clone());
                newly_discovered.push(url);
            }
        }
        if !to_prepend.is_empty() {
            let entry = self.panel_prs.entry(worktree_path.to_owned()).or_default();
            to_prepend.append(entry);
            *entry = to_prepend;
            changed = true;
        }
        if refined_watch {
            self.save_pr_watch(cx);
        }
        // Apply defaults immediately when a branch scan already fetched the PR
        // detail before transcript discovery confirmed this session opened it.
        // For open/draft PRs, trigger a fresh poll before acting so Merge when
        // ready and Auto-fix never act on stale cached checks or reviews.
        let mut to_poll = Vec::new();
        for url in newly_discovered {
            if self.pr_watch.get(&url).dismissed {
                continue;
            }
            if let Some(detail) = self.pr_statuses.get(&url).and_then(|(_, d)| d.clone()) {
                if !self.pr_work.loaded {
                    self.pr_work.poll_after_load.insert(url);
                } else {
                    let newly_enabled_auto_fix = self.apply_pr_defaults(&url, &detail, cx);
                    let is_active = self.pr_watch.prs.get(&url).is_some_and(Watch::is_active);
                    if newly_enabled_auto_fix || is_active {
                        if matches!(detail.state, DetailState::Open | DetailState::Draft) {
                            self.poll_pr(url, cx);
                        } else {
                            self.act_on_pr(&url, &detail, None, cx);
                        }
                    }
                }
            } else if !self.pr_work.is_polling(&url) {
                to_poll.push(url);
            }
        }
        for url in to_poll {
            self.poll_pr_or_queue(url, cx);
        }
        changed
    }

    /// Pull requests a session mentions, for the Session panel to show. They
    /// say nothing of which agent or worktree they are of.
    pub(super) fn note_mentioned_prs(&mut self, urls: &[String], cx: &mut Context<Self>) {
        self.poll_new_prs(urls, cx);
    }

    /// Ask GitHub about those of `urls` nothing is known of yet.
    fn poll_new_prs(&mut self, urls: &[String], cx: &mut Context<Self>) {
        for url in urls.iter().map(|url| pr_key(url)).filter(|url| !url.is_empty()) {
            if !self.pr_watch.get(&url).dismissed
                && !self.pr_statuses.contains_key(&url)
                && !self.pr_work.is_polling(&url)
            {
                self.poll_pr_or_queue(url, cx);
            }
        }
    }

    fn maybe_discover_session_prs(&mut self, cx: &mut Context<Self>) {
        if self.pr_work.scanning_transcripts {
            return;
        }
        if self.pr_work.last_transcript_scan.is_some_and(|at| at.elapsed() < TRANSCRIPT_SCAN_EVERY)
        {
            return;
        }
        self.discover_session_prs(cx);
    }

    /// Scan agent transcripts across all worktrees (focused or background,
    /// hydrated or unhydrated, local and connected SSH hosts) off the main
    /// thread so PRs created by background agents are noticed without needing
    /// focus or the Session panel. Inactive local sessions are only marked
    /// complete once a read actually reaches EOF so missing/unreadable or
    /// > 64 MiB transcripts keep progressing on later scans.
    pub(super) fn discover_session_prs(&mut self, cx: &mut Context<Self>) {
        let scan_local = !self.pr_work.scanning_transcripts;
        let scan_hosts = self.pr_work.scanning_host_transcripts == 0;
        if !scan_local && !scan_hosts {
            return;
        }
        self.pr_work.last_transcript_scan = Some(Instant::now());

        if scan_hosts {
            self.discover_host_session_prs(cx);
        }
        if !scan_local {
            return;
        }

        // `(worktree, terminal_id, kind, session_id, is_live, request)`
        let mut targets: Vec<(
            String,
            Option<String>,
            InsightsAgentKind,
            String,
            bool,
            InsightsRequest,
        )> = Vec::new();
        let mut seen: HashSet<(String, InsightsAgentKind, String)> = HashSet::new();

        // 1. All live local hosted agents (even in unhydrated background worktrees).
        for (terminal_id, hosted) in &self.hosted {
            if tempest_term::hosted::is_remote(&hosted.address)
                || hosted.worktree.is_empty()
                || hosts::parse_host_path(&hosted.worktree).is_some()
            {
                continue;
            }
            let (Some(kind), Some(session_id)) =
                (background_transcript_agent_kind(&hosted.kind), hosted.session.as_ref())
            else {
                continue;
            };
            let key = (hosted.worktree.clone(), kind, session_id.clone());
            self.pr_work.scanned_inactive_sessions.remove(&key);
            if seen.insert(key) {
                targets.push((
                    hosted.worktree.clone(),
                    Some(terminal_id.clone()),
                    kind,
                    session_id.clone(),
                    true,
                    InsightsRequest {
                        workspace_path: hosted.worktree.clone(),
                        agent_kind: Some(kind),
                        session_id: Some(session_id.clone()),
                    },
                ));
            }
        }

        // 2. Agent tabs in all hydrated trees and detached windows.
        let mut tree_tabs: Vec<(String, Option<String>, InsightsAgentKind, String, bool)> =
            Vec::new();
        for (worktree, tree) in self.all_trees() {
            if hosts::parse_host_path(worktree).is_some() {
                continue;
            }
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    let (Some(kind), Some(session_id)) =
                        (tab_background_transcript_agent_kind(tab.kind), tab.session_id.as_ref())
                    else {
                        continue;
                    };
                    let is_live = tab.terminal_id.as_deref().is_some_and(|tid| {
                        self.hosted.contains_key(tid)
                            || self.terminals.contains_key(&(worktree.to_owned(), tid.to_owned()))
                    });
                    tree_tabs.push((
                        worktree.to_owned(),
                        tab.terminal_id.clone(),
                        kind,
                        session_id.clone(),
                        is_live,
                    ));
                }
            }
        }
        for (worktree, terminal_id, kind, session_id, is_live) in tree_tabs {
            let key = (worktree.clone(), kind, session_id.clone());
            if is_live {
                self.pr_work.scanned_inactive_sessions.remove(&key);
            } else if self.pr_work.scanned_inactive_sessions.contains(&key) {
                continue;
            }
            if seen.insert(key) {
                targets.push((
                    worktree.clone(),
                    terminal_id,
                    kind,
                    session_id.clone(),
                    is_live,
                    InsightsRequest {
                        workspace_path: worktree,
                        agent_kind: Some(kind),
                        session_id: Some(session_id),
                    },
                ));
            }
        }

        // 3. Persisted agent tabs for known local worktrees not yet hydrated.
        if let Some(session) = &self.session {
            let local_worktrees: Vec<String> = self
                .worktrees
                .values()
                .flatten()
                .map(|wt| wt.path.clone())
                .filter(|path| !self.trees.contains_key(path))
                .collect();
            for worktree in local_worktrees {
                let Some(state) = session.pane_state(&worktree) else {
                    continue;
                };
                for tab in state.tabs() {
                    let (Some(kind), Some(session_id)) =
                        (background_transcript_agent_kind(&tab.kind), tab.session_id.as_ref())
                    else {
                        continue;
                    };
                    let key = (worktree.clone(), kind, session_id.clone());
                    if self.pr_work.scanned_inactive_sessions.contains(&key) {
                        continue;
                    }
                    if seen.insert(key) {
                        targets.push((
                            worktree.clone(),
                            tab.terminal_id.clone(),
                            kind,
                            session_id.clone(),
                            false,
                            InsightsRequest {
                                workspace_path: worktree.clone(),
                                agent_kind: Some(kind),
                                session_id: Some(session_id.clone()),
                            },
                        ));
                    }
                }
            }
        }

        if targets.is_empty() {
            // Nor is one left that could not be read, such as of a closed tab.
            self.pr_work.transcripts_behind = Some(HashSet::new());
            self.let_go_of_others_prs(cx);
            return;
        }

        self.pr_work.scanning_transcripts = true;
        let history = self.history.clone();
        let service = self.insights_service.clone();
        cx.spawn(async move |this, cx| {
            let (found, completed_inactive, behind) = cx
                .background_executor()
                .spawn(async move {
                    let mut results: Vec<(String, Option<String>, Vec<String>)> = Vec::new();
                    let mut completed: Vec<(String, InsightsAgentKind, String)> = Vec::new();
                    let mut behind: HashSet<String> = HashSet::new();
                    for (worktree, terminal_id, kind, session_id, is_live, request) in targets {
                        let (prs, caught_up) =
                            service.lock().pull_requests_checked(history.aggregator(), &request);
                        if !caught_up {
                            behind.insert(worktree.clone());
                        }
                        if !is_live && caught_up {
                            completed.push((worktree.clone(), kind, session_id));
                        }
                        let mut urls: Vec<String> = Vec::new();
                        for pr in prs.iter().rev() {
                            let url = pr_key(&pr.url);
                            if !urls.contains(&url) {
                                urls.push(url);
                            }
                        }
                        if !urls.is_empty() {
                            results.push((worktree, terminal_id, urls));
                        }
                    }
                    (results, completed, behind)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pr_work.scanning_transcripts = false;
                for key in completed_inactive {
                    this.pr_work.scanned_inactive_sessions.insert(key);
                }
                let mut changed = false;
                for (worktree, terminal_id, urls) in found {
                    if !this.is_known_worktree(&worktree) {
                        continue;
                    }
                    if this.record_panel_prs(&worktree, &urls, terminal_id.as_deref(), cx) {
                        changed = true;
                    }
                }
                this.pr_work.transcripts_behind = Some(behind);
                this.let_go_of_others_prs(cx);
                if changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Scan live and saved agent transcripts on connected SSH hosts in one
    /// background task per machine so a slow host never stalls local transcript
    /// discovery, and closed/exited SSH sessions are scanned once until caught up.
    fn discover_host_session_prs(&mut self, cx: &mut Context<Self>) {
        struct HostTarget {
            worktree: String,
            terminal_id: Option<String>,
            kind: InsightsAgentKind,
            session_id: String,
            is_live: bool,
            host_session: tempest_history::HostSession,
            request: InsightsRequest,
        }
        let mut by_machine: HashMap<String, Vec<HostTarget>> = HashMap::new();
        let mut skipped_behind: HashMap<String, HashSet<String>> = HashMap::new();
        let mut seen: HashSet<(String, InsightsAgentKind, String)> = HashSet::new();
        let mut resumed_live: Vec<(String, InsightsAgentKind, String)> = Vec::new();
        let mut push_target = |this: &Self,
                               worktree: String,
                               terminal_id: Option<String>,
                               kind: InsightsAgentKind,
                               session_id: String,
                               is_live: bool| {
            let Some((machine, _)) = hosts::parse_host_path(&worktree) else {
                return;
            };
            if !this.machines.iter().any(|m| m.name == machine && m.is_connected()) {
                return;
            }
            let key = (worktree.clone(), kind, session_id.clone());
            if is_live {
                resumed_live.push(key.clone());
            } else if this.pr_work.scanned_inactive_sessions.contains(&key) {
                return;
            }
            let Some(host_session) = this.host_session(&worktree) else {
                skipped_behind.entry(machine.to_owned()).or_default().insert(worktree);
                return;
            };
            if !seen.insert(key) {
                return;
            }
            by_machine.entry(machine.to_owned()).or_default().push(HostTarget {
                worktree: worktree.clone(),
                terminal_id,
                kind,
                session_id: session_id.clone(),
                is_live,
                host_session,
                request: InsightsRequest {
                    workspace_path: worktree,
                    agent_kind: Some(kind),
                    session_id: Some(session_id),
                },
            });
        };

        // 1. Live hosted agents on connected SSH hosts.
        for (terminal_id, hosted) in &self.hosted {
            let (Some(kind), Some(session_id)) =
                (background_transcript_agent_kind(&hosted.kind), hosted.session.as_ref())
            else {
                continue;
            };
            push_target(
                self,
                hosted.worktree.clone(),
                Some(terminal_id.clone()),
                kind,
                session_id.clone(),
                true,
            );
        }

        // 2. Agent tabs in hydrated trees and detached windows for SSH host folders.
        let mut host_tree_tabs: Vec<(String, Option<String>, InsightsAgentKind, String, bool)> =
            Vec::new();
        for (worktree, tree) in self.all_trees() {
            if hosts::parse_host_path(worktree).is_none() {
                continue;
            }
            for pane in tree.all_panes() {
                for tab in &pane.tabs {
                    let (Some(kind), Some(session_id)) =
                        (tab_background_transcript_agent_kind(tab.kind), tab.session_id.as_ref())
                    else {
                        continue;
                    };
                    let is_live =
                        tab.terminal_id.as_deref().is_some_and(|tid| self.hosted.contains_key(tid));
                    host_tree_tabs.push((
                        worktree.to_owned(),
                        tab.terminal_id.clone(),
                        kind,
                        session_id.clone(),
                        is_live,
                    ));
                }
            }
        }
        for (worktree, terminal_id, kind, session_id, is_live) in host_tree_tabs {
            push_target(self, worktree, terminal_id, kind, session_id, is_live);
        }

        // 3. Persisted agent tabs for SSH host folders not yet hydrated.
        if let Some(session) = &self.session {
            let host_worktrees: Vec<String> = self
                .host_folders
                .folders
                .iter()
                .map(|folder| folder.worktree_path())
                .filter(|path| !path.is_empty() && !self.trees.contains_key(path))
                .collect();
            for worktree in host_worktrees {
                let Some(state) = session.pane_state(&worktree) else {
                    continue;
                };
                for tab in state.tabs() {
                    let (Some(kind), Some(session_id)) =
                        (background_transcript_agent_kind(&tab.kind), tab.session_id.as_ref())
                    else {
                        continue;
                    };
                    push_target(
                        self,
                        worktree.clone(),
                        tab.terminal_id.clone(),
                        kind,
                        session_id.clone(),
                        false,
                    );
                }
            }
        }

        for key in resumed_live {
            self.pr_work.scanned_inactive_sessions.remove(&key);
        }

        let mut idle_machines: Vec<String> = self
            .host_folders
            .folders
            .iter()
            .map(|folder| folder.machine.as_str())
            .chain(skipped_behind.keys().map(String::as_str))
            .filter(|machine| {
                !by_machine.contains_key(*machine)
                    && self.machines.iter().any(|m| m.name == *machine && m.is_connected())
            })
            .map(str::to_owned)
            .collect();
        idle_machines.sort_unstable();
        idle_machines.dedup();
        let mut updated_idle = false;
        for machine in idle_machines {
            let behind = skipped_behind.remove(&machine).unwrap_or_default();
            self.pr_work.host_transcripts_behind.insert(machine, behind);
            updated_idle = true;
        }
        if updated_idle {
            self.let_go_of_others_prs(cx);
        }

        for (machine, targets) in by_machine {
            let mut initial_behind = skipped_behind.remove(&machine).unwrap_or_default();
            self.pr_work.scanning_host_transcripts += 1;
            self.pr_work.host_transcripts_scanning.insert(machine.clone());
            cx.spawn(async move |this, cx| {
                let (found, completed_inactive, caught_up_sessions, behind) = cx
                    .background_executor()
                    .spawn(async move {
                        let mut results: Vec<(String, Option<String>, Vec<String>)> = Vec::new();
                        let mut completed: Vec<(String, InsightsAgentKind, String)> = Vec::new();
                        let mut scanned: Vec<(String, InsightsAgentKind, String)> = Vec::new();
                        for target in targets {
                            let Ok((prs, caught_up)) =
                                target.host_session.pull_requests_checked(&target.request)
                            else {
                                initial_behind.insert(target.worktree);
                                continue;
                            };
                            if caught_up {
                                let key = (
                                    target.worktree.clone(),
                                    target.kind,
                                    target.session_id.clone(),
                                );
                                scanned.push(key.clone());
                                if !target.is_live {
                                    completed.push(key);
                                }
                            } else {
                                initial_behind.insert(target.worktree.clone());
                            }
                            let mut urls: Vec<String> = Vec::new();
                            for pr in prs.iter().rev() {
                                let url = pr_key(&pr.url);
                                if !urls.contains(&url) {
                                    urls.push(url);
                                }
                            }
                            if !urls.is_empty() {
                                results.push((target.worktree, target.terminal_id, urls));
                            }
                        }
                        (results, completed, scanned, initial_behind)
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.pr_work.scanning_host_transcripts =
                        this.pr_work.scanning_host_transcripts.saturating_sub(1);
                    this.pr_work.host_transcripts_scanning.remove(&machine);
                    for key in completed_inactive {
                        this.pr_work.scanned_inactive_sessions.insert(key);
                    }
                    for key in caught_up_sessions {
                        this.pr_work.scanned_host_sessions.insert(key);
                    }
                    let mut changed = false;
                    for (worktree, terminal_id, urls) in found {
                        if !this.is_known_worktree(&worktree) {
                            continue;
                        }
                        if this.record_panel_prs(&worktree, &urls, terminal_id.as_deref(), cx) {
                            changed = true;
                        }
                    }
                    this.pr_work.host_transcripts_behind.insert(machine, behind);
                    this.let_go_of_others_prs(cx);
                    if changed {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn maybe_discover_branch_prs(&mut self, cx: &mut Context<Self>) {
        if self.pr_work.scanning_branches > 0 {
            return;
        }
        if self.pr_work.last_branch_scan.is_some_and(|at| at.elapsed() < BRANCH_SCAN_EVERY) {
            return;
        }
        self.discover_branch_prs(cx);
    }

    /// Ask GitHub once per repository for open pull requests and match them
    /// against all worktrees (including unfocused and unhydrated ones). Each
    /// repository and host machine runs in its own background task so a slow
    /// host cannot delay local matches or widen branch-switch windows, and any
    /// truncated open-PR page falls back to a targeted `--head` lookup.
    pub(super) fn discover_branch_prs(&mut self, cx: &mut Context<Self>) {
        if self.pr_work.scanning_branches > 0 {
            return;
        }
        self.pr_work.last_branch_scan = Some(Instant::now());

        struct CheckoutMeta {
            repo_slug: String,
            number: u64,
            branch: Option<String>,
            head_oid: String,
        }
        struct LocalBranchScanBatch {
            repo_path: PathBuf,
            vcs: VcsType,
            worktrees: Vec<String>,
            pr_checkouts: HashMap<String, CheckoutMeta>,
        }
        let mut local_batches: Vec<LocalBranchScanBatch> = Vec::new();
        for repo in &self.repos {
            let candidates: Vec<String> = self
                .worktrees
                .get(&repo.id)
                .into_iter()
                .flatten()
                .map(|wt| wt.path.clone())
                .collect();
            if !candidates.is_empty() {
                let mut pr_checkouts: HashMap<String, CheckoutMeta> = HashMap::new();
                for wt in &candidates {
                    if let Some(link) = self.pr_checkouts.get(wt)
                        && pr::is_valid_repo_slug(&link.repo_slug)
                        && link.number > 0
                    {
                        pr_checkouts.insert(
                            wt.clone(),
                            CheckoutMeta {
                                repo_slug: link.repo_slug.clone(),
                                number: link.number,
                                branch: link.branch.clone(),
                                head_oid: link.head_oid.clone(),
                            },
                        );
                    }
                }
                local_batches.push(LocalBranchScanBatch {
                    repo_path: PathBuf::from(&repo.path),
                    vcs: repo.vcs_type,
                    worktrees: candidates,
                    pr_checkouts,
                });
            }
        }

        let mut host_batches: HashMap<String, Vec<(String, BoundHcRunner, String)>> =
            HashMap::new();
        for folder in &self.host_folders.folders {
            if !self.machines.iter().any(|m| m.name == folder.machine && m.is_connected()) {
                continue;
            }
            let Ok(runner) = self.bound_host_runner(&folder.machine) else {
                continue;
            };
            let wt_path = folder.worktree_path();
            if wt_path.is_empty() {
                continue;
            }
            host_batches.entry(folder.machine.clone()).or_default().push((
                wt_path,
                runner,
                folder.path.clone(),
            ));
        }

        if local_batches.is_empty() && host_batches.is_empty() {
            return;
        }

        let tools = self.pr_tools();

        for LocalBranchScanBatch { repo_path, vcs, worktrees, pr_checkouts } in local_batches {
            self.pr_work.scanning_branches += 1;
            let tools = tools.clone();
            cx.spawn(async move |this, cx| {
                let (discovered, repo_snapshots) = cx
                    .background_executor()
                    .spawn(async move {
                        let mut heads: Vec<(String, String)> = Vec::new();
                        let mut detached: Vec<String> = Vec::new();
                        let mut jj_review_targets: Vec<(String, String, u64, String)> = Vec::new();
                        for wt in worktrees {
                            if vcs == VcsType::Jj
                                && let Some(link) = pr_checkouts.get(&wt)
                            {
                                let wt_path = PathBuf::from(&wt);
                                match review::jj_working_copy_has_bookmarks(&tools, &wt_path) {
                                    Some(false) => {
                                        match review::worktree_contains_commit(
                                            &tools,
                                            &wt_path,
                                            VcsType::Jj,
                                            &link.head_oid,
                                        ) {
                                            Some(true) => {
                                                jj_review_targets.push((
                                                    wt,
                                                    link.repo_slug.clone(),
                                                    link.number,
                                                    link.head_oid.clone(),
                                                ));
                                                continue;
                                            }
                                            Some(false) => {}
                                            // Transient jj error: leave existing state intact.
                                            None => continue,
                                        }
                                    }
                                    Some(true) => {}
                                    // Transient jj error: leave existing state intact.
                                    None => continue,
                                }
                            }
                            match pr::current_head_checked(&tools, &PathBuf::from(&wt), vcs) {
                                Ok(Some(head)) => heads.push((wt, head)),
                                Ok(None) => detached.push(wt),
                                Err(_) => {}
                            }
                        }
                        let needs_open = !heads.is_empty() || !jj_review_targets.is_empty();
                        let origin_slug =
                            needs_open.then(|| pr::origin_slug(&tools, &repo_path)).flatten();
                        let origin_key = origin_slug.as_deref().map(str::to_ascii_lowercase);
                        let mut open_by_repo: HashMap<String, Option<OpenBranchPrs>> =
                            HashMap::new();
                        if let Some(slug) = origin_slug.as_deref() {
                            open_by_repo.insert(
                                slug.to_ascii_lowercase(),
                                detail::open_branch_prs_in(&tools, slug, &repo_path).ok(),
                            );
                        }
                        let mut scanned: Vec<DiscoveredBranchWorktree> = detached
                            .into_iter()
                            .map(|wt| DiscoveredBranchWorktree {
                                worktree_path: wt,
                                vcs,
                                head: None,
                                pushed_head: None,
                                expected_push_target: None,
                                prs: Vec::new(),
                                is_review_checkout: false,
                                partial: false,
                                checked_repos: Vec::new(),
                                jj_review_head_oid: None,
                            })
                            .collect();
                        for (wt, slug, number, head_oid) in jj_review_targets {
                            let open_for_slug = open_by_repo
                                .get(&slug.to_ascii_lowercase())
                                .and_then(Option::as_ref);
                            if let Some(prs) = lookup_review_checkout_pr(
                                &tools,
                                open_for_slug,
                                &slug,
                                number,
                                &repo_path,
                            ) {
                                scanned.push(DiscoveredBranchWorktree {
                                    worktree_path: wt,
                                    vcs,
                                    head: None,
                                    pushed_head: None,
                                    expected_push_target: None,
                                    prs,
                                    is_review_checkout: true,
                                    partial: false,
                                    checked_repos: Vec::new(),
                                    jj_review_head_oid: Some(head_oid),
                                });
                            }
                        }
                        let mut cached_remotes: Option<Vec<(String, String)>> = None;
                        let lookup_in_repo =
                            |open: &OpenBranchPrs,
                             head: &str,
                             pushed_to: Option<&[String]>,
                             found: &mut Vec<BranchPr>,
                             seen_keys: &mut HashSet<String>,
                             any_failed: &mut bool| {
                                let prs = if open.truncated {
                                    match detail::open_branch_prs_for_head_matching(
                                        &tools,
                                        &open.owner_repo,
                                        head,
                                        pushed_to,
                                        &repo_path,
                                    ) {
                                        Ok(prs) => prs,
                                        Err(_) => {
                                            *any_failed = true;
                                            return;
                                        }
                                    }
                                } else {
                                    open.prs_for_branch(head, pushed_to)
                                };
                                for pr in prs {
                                    let key = pr_key(&pr.url);
                                    if key.is_empty() || seen_keys.insert(key) {
                                        found.push(pr);
                                    }
                                }
                            };
                        for (wt, head_before) in heads {
                            // 1. Persisted Git PR checkout link matching the current branch.
                            if let Some(link) = pr_checkouts.get(&wt)
                                && link.branch.as_deref() == Some(head_before.as_str())
                            {
                                let open_for_slug = open_by_repo
                                    .get(&link.repo_slug.to_ascii_lowercase())
                                    .and_then(Option::as_ref);
                                if let Some(prs) = lookup_review_checkout_pr(
                                    &tools,
                                    open_for_slug,
                                    &link.repo_slug,
                                    link.number,
                                    &repo_path,
                                ) {
                                    scanned.push(DiscoveredBranchWorktree {
                                        worktree_path: wt,
                                        vcs,
                                        head: Some(head_before),
                                        pushed_head: None,
                                        expected_push_target: None,
                                        prs,
                                        is_review_checkout: true,
                                        partial: false,
                                        checked_repos: Vec::new(),
                                        jj_review_head_oid: None,
                                    });
                                }
                                continue;
                            }
                            // 2. Ordinary PR(s) whose headRefName matches the remote branch
                            //    name this branch is pushed under: check `origin` (same-repo
                            //    PRs when pushed to `origin`, or cross-repo PRs from the
                            //    branch's own fork into `origin`) and each repository the
                            //    branch is pushed to (fetched at most once per repository).
                            //    When a page is truncated, run the per-head `--head` fallback
                            //    so older open PRs are never hidden by the 500-PR page cap.
                            let push_target = review::push_target(
                                &tools,
                                std::path::Path::new(&wt),
                                &head_before,
                            );
                            let (
                                ordinary_branch_prs,
                                ordinary_scan_failed,
                                checked_repos,
                                lookup_head,
                            ) = match &push_target {
                                PushTarget::Unread => match origin_key
                                    .as_deref()
                                    .and_then(|key| open_by_repo.get(key).and_then(Option::as_ref))
                                {
                                    Some(open) => {
                                        let mut found = Vec::new();
                                        let mut seen_keys = HashSet::new();
                                        let mut any_failed = false;
                                        lookup_in_repo(
                                            open,
                                            &head_before,
                                            None,
                                            &mut found,
                                            &mut seen_keys,
                                            &mut any_failed,
                                        );
                                        let repos = if any_failed {
                                            Vec::new()
                                        } else {
                                            vec![open.owner_repo.to_ascii_lowercase()]
                                        };
                                        (
                                            (!found.is_empty() || !any_failed).then_some(found),
                                            any_failed,
                                            repos,
                                            Some(head_before.clone()),
                                        )
                                    }
                                    None => (None, origin_key.is_some(), Vec::new(), None),
                                },
                                PushTarget::Unknown => (Some(Vec::new()), false, Vec::new(), None),
                                PushTarget::Known { slugs, branch } => match branch.as_deref() {
                                    Some(remote_head) if !slugs.is_empty() => {
                                        let mut found = Vec::new();
                                        let mut seen_keys = HashSet::new();
                                        let mut any_failed = false;
                                        let mut checked_repos: HashSet<String> = HashSet::new();
                                        let mut succeeded_repos: Vec<String> = Vec::new();
                                        if let Some(origin_key) = origin_key.as_deref() {
                                            checked_repos.insert(origin_key.to_owned());
                                            if let Some(open) = open_by_repo
                                                .get(origin_key)
                                                .and_then(Option::as_ref)
                                            {
                                                let before = any_failed;
                                                lookup_in_repo(
                                                    open,
                                                    remote_head,
                                                    Some(slugs),
                                                    &mut found,
                                                    &mut seen_keys,
                                                    &mut any_failed,
                                                );
                                                if any_failed == before {
                                                    succeeded_repos.push(origin_key.to_owned());
                                                }
                                            } else {
                                                any_failed = true;
                                            }
                                        }
                                        for slug in slugs {
                                            let key = slug.to_ascii_lowercase();
                                            if !checked_repos.insert(key.clone()) {
                                                continue;
                                            }
                                            let open = open_by_repo
                                                .entry(key.clone())
                                                .or_insert_with(|| {
                                                    detail::open_branch_prs_in(
                                                        &tools, slug, &repo_path,
                                                    )
                                                    .ok()
                                                });
                                            if let Some(open) = open.as_ref() {
                                                let before = any_failed;
                                                lookup_in_repo(
                                                    open,
                                                    remote_head,
                                                    Some(slugs),
                                                    &mut found,
                                                    &mut seen_keys,
                                                    &mut any_failed,
                                                );
                                                if any_failed == before {
                                                    succeeded_repos.push(key);
                                                }
                                            } else {
                                                any_failed = true;
                                            }
                                        }
                                        (
                                            (!found.is_empty() || !any_failed).then_some(found),
                                            any_failed,
                                            succeeded_repos,
                                            Some(remote_head.to_owned()),
                                        )
                                    }
                                    _ => (Some(Vec::new()), false, Vec::new(), None),
                                },
                            };
                            if let Some(prs) =
                                ordinary_branch_prs.as_ref().filter(|prs| !prs.is_empty())
                            {
                                scanned.push(DiscoveredBranchWorktree {
                                    worktree_path: wt,
                                    vcs,
                                    head: Some(head_before),
                                    pushed_head: lookup_head,
                                    expected_push_target: Some(push_target),
                                    prs: prs.clone(),
                                    is_review_checkout: false,
                                    partial: ordinary_scan_failed,
                                    checked_repos,
                                    jj_review_head_oid: None,
                                });
                                continue;
                            }
                            // 3. Unlinked Git PR checkout branch (`tempest/pr-<n>` or
                            //    `tempest/pr-<remote>-<n>`, e.g. created before
                            //    `pr-checkouts.json` existed). Skip if the ordinary
                            //    branch lookup failed partway through so an incomplete
                            //    scan cannot misclassify an ordinary branch as a review
                            //    checkout.
                            if !ordinary_scan_failed
                                && vcs == VcsType::Git
                                && let Some((remote_hint, number)) =
                                    review::parse_review_branch(&head_before)
                            {
                                let target = match remote_hint {
                                    None => origin_key
                                        .as_deref()
                                        .and_then(|key| {
                                            open_by_repo.get(key).and_then(Option::as_ref)
                                        })
                                        .map(|open| (open.owner_repo.clone(), number)),
                                    Some(_) => {
                                        let remotes = cached_remotes.get_or_insert_with(|| {
                                            pr::list_repo_remotes(&tools, &repo_path)
                                                .unwrap_or_default()
                                        });
                                        review::resolve_review_branch_target(remotes, &head_before)
                                    }
                                };
                                if let Some((slug, number)) = target {
                                    let open_for_slug = open_by_repo
                                        .get(&slug.to_ascii_lowercase())
                                        .and_then(Option::as_ref);
                                    if let Some(prs) = lookup_review_checkout_pr(
                                        &tools,
                                        open_for_slug,
                                        &slug,
                                        number,
                                        &repo_path,
                                    ) {
                                        scanned.push(DiscoveredBranchWorktree {
                                            worktree_path: wt,
                                            vcs,
                                            head: Some(head_before),
                                            pushed_head: None,
                                            expected_push_target: Some(push_target),
                                            prs,
                                            is_review_checkout: true,
                                            partial: false,
                                            checked_repos: Vec::new(),
                                            jj_review_head_oid: None,
                                        });
                                    }
                                    continue;
                                }
                            }
                            if let Some(branch_prs) = ordinary_branch_prs {
                                scanned.push(DiscoveredBranchWorktree {
                                    worktree_path: wt,
                                    vcs,
                                    head: Some(head_before),
                                    pushed_head: lookup_head,
                                    expected_push_target: Some(push_target),
                                    prs: branch_prs,
                                    is_review_checkout: false,
                                    partial: ordinary_scan_failed,
                                    checked_repos,
                                    jj_review_head_oid: None,
                                });
                            }
                        }
                        let repo_snapshots: Vec<(String, HashSet<u64>)> = open_by_repo
                            .into_values()
                            .flatten()
                            .filter(|open| !open.truncated)
                            .map(|open| {
                                let numbers: HashSet<u64> =
                                    open.by_number.keys().copied().collect();
                                (open.owner_repo, numbers)
                            })
                            .collect();
                        // Re-verify every scanned worktree's head and push target right
                        // before returning so a branch switch or push-mapping edit during
                        // `gh` (including any truncated `--head` fallback) drops the entry.
                        let verified = scanned
                            .into_iter()
                            .filter(|item| {
                                let wt_path = PathBuf::from(&item.worktree_path);
                                if item.vcs == VcsType::Jj
                                    && let Some(expected_oid) = item.jj_review_head_oid.as_deref()
                                {
                                    review::jj_working_copy_has_bookmarks(&tools, &wt_path)
                                        == Some(false)
                                        && review::worktree_contains_commit(
                                            &tools,
                                            &wt_path,
                                            VcsType::Jj,
                                            expected_oid,
                                        ) == Some(true)
                                } else {
                                    if pr::current_head_checked(&tools, &wt_path, item.vcs).ok()
                                        != Some(item.head.clone())
                                    {
                                        return false;
                                    }
                                    if let (Some(head), Some(expected)) =
                                        (item.head.as_deref(), item.expected_push_target.as_ref())
                                    {
                                        review::push_target(&tools, &wt_path, head) == *expected
                                    } else {
                                        true
                                    }
                                }
                            })
                            .collect();
                        (verified, repo_snapshots)
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.pr_work.scanning_branches =
                        this.pr_work.scanning_branches.saturating_sub(1);
                    this.apply_discovered_branch_prs(discovered, repo_snapshots, cx);
                });
            })
            .detach();
        }

        for (_, candidates) in host_batches {
            self.pr_work.scanning_branches += 1;
            let tools = tools.clone();
            cx.spawn(async move |this, cx| {
                let (discovered, repo_snapshots) = cx
                    .background_executor()
                    .spawn(async move {
                        let mut host_open_cache: HashMap<String, Option<OpenBranchPrs>> =
                            HashMap::new();
                        struct ScannedHostWorktree {
                            wt_path: String,
                            runner: BoundHcRunner,
                            folder: String,
                            head: Option<String>,
                            pushed_head: Option<String>,
                            expected_push_target: Option<PushTarget>,
                            prs: Vec<BranchPr>,
                            is_review_checkout: bool,
                        }
                        let mut scanned: Vec<ScannedHostWorktree> = Vec::new();
                        for (wt_path, runner, folder) in candidates {
                            if runner.is_lost() {
                                break;
                            }
                            let head_before =
                                match pr_host::current_branch_checked(&runner, &folder) {
                                    Ok(head) => head,
                                    Err(_) => continue,
                                };
                            let Some(head_before) = head_before else {
                                scanned.push(ScannedHostWorktree {
                                    wt_path,
                                    runner,
                                    folder,
                                    head: None,
                                    pushed_head: None,
                                    expected_push_target: None,
                                    prs: Vec::new(),
                                    is_review_checkout: false,
                                });
                                continue;
                            };
                            let Ok(slug) = pr_host::origin_slug(&runner, &folder) else {
                                continue;
                            };
                            let cache_key = slug.to_ascii_lowercase();
                            let open = host_open_cache.entry(cache_key).or_insert_with(|| {
                                detail::open_branch_prs_in(&tools, &slug, &gh_cwd_here()).ok()
                            });
                            let Some(open) = open.as_ref() else {
                                continue;
                            };
                            // Match against the remote branch name this branch is pushed
                            // under in `open.owner_repo` (empty when pushed elsewhere).
                            let push_target = pr_host::push_target(&runner, &folder, &head_before);
                            let lookup_head = push_target
                                .branch_in(&open.owner_repo, &head_before)
                                .map(str::to_owned);
                            let branch_prs = match lookup_head.as_deref() {
                                None => Vec::new(),
                                Some(remote_head) if open.truncated => {
                                    match detail::open_branch_prs_for_head(
                                        &tools,
                                        &open.owner_repo,
                                        remote_head,
                                        &gh_cwd_here(),
                                    ) {
                                        Ok(prs) => prs,
                                        Err(_) => match open.prs.get(remote_head).cloned() {
                                            Some(prs) => prs,
                                            None => continue,
                                        },
                                    }
                                }
                                Some(remote_head) => {
                                    open.prs.get(remote_head).cloned().unwrap_or_default()
                                }
                            };
                            if branch_prs.is_empty()
                                && let Some((None, number)) =
                                    review::parse_review_branch(&head_before)
                            {
                                let Some(prs) = lookup_review_checkout_pr(
                                    &tools,
                                    Some(open),
                                    &open.owner_repo,
                                    number,
                                    &gh_cwd_here(),
                                ) else {
                                    continue;
                                };
                                scanned.push(ScannedHostWorktree {
                                    wt_path,
                                    runner,
                                    folder,
                                    head: Some(head_before),
                                    pushed_head: None,
                                    expected_push_target: Some(push_target),
                                    prs,
                                    is_review_checkout: true,
                                });
                                continue;
                            }
                            scanned.push(ScannedHostWorktree {
                                wt_path,
                                runner,
                                folder,
                                head: Some(head_before),
                                pushed_head: lookup_head,
                                expected_push_target: Some(push_target),
                                prs: branch_prs,
                                is_review_checkout: false,
                            });
                        }
                        let snapshots: Vec<(String, HashSet<u64>)> = host_open_cache
                            .into_values()
                            .flatten()
                            .filter(|open| !open.truncated)
                            .map(|open| {
                                let numbers = open.by_number.keys().copied().collect();
                                (open.owner_repo, numbers)
                            })
                            .collect();
                        let verified = scanned
                            .into_iter()
                            .filter(|item| {
                                if pr_host::current_branch_checked(&item.runner, &item.folder).ok()
                                    != Some(item.head.clone())
                                {
                                    return false;
                                }
                                if let (Some(head), Some(expected)) =
                                    (item.head.as_deref(), item.expected_push_target.as_ref())
                                {
                                    pr_host::push_target(&item.runner, &item.folder, head)
                                        == *expected
                                } else {
                                    true
                                }
                            })
                            .map(|item| DiscoveredBranchWorktree {
                                worktree_path: item.wt_path,
                                vcs: VcsType::Git,
                                head: item.head,
                                pushed_head: item.pushed_head,
                                expected_push_target: None,
                                prs: item.prs,
                                is_review_checkout: item.is_review_checkout,
                                partial: false,
                                checked_repos: Vec::new(),
                                jj_review_head_oid: None,
                            })
                            .collect();
                        (verified, snapshots)
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.pr_work.scanning_branches =
                        this.pr_work.scanning_branches.saturating_sub(1);
                    this.apply_discovered_branch_prs(discovered, repo_snapshots, cx);
                });
            })
            .detach();
        }
    }

    fn apply_discovered_branch_prs(
        &mut self,
        discovered: Vec<DiscoveredBranchWorktree>,
        repo_snapshots: Vec<(String, HashSet<u64>)>,
        cx: &mut Context<Self>,
    ) {
        let scanned_at = Instant::now();
        let mut changed = false;
        let mut stale_urls: Vec<String> = Vec::new();
        for mut item in discovered {
            if !self.is_known_worktree(&item.worktree_path) {
                continue;
            }
            // Drop any PR with an unsafe or credential-bearing URL before
            // caching or persisting it to session state.
            item.prs.retain(|pr| {
                let key = pr_key(&pr.url);
                !key.is_empty() && tempest_core::pr::checks::safe_http_url(&key).is_some()
            });
            if self.discovered_branch_heads.get(&item.worktree_path) != Some(&item.head) {
                self.discovered_branch_heads.insert(item.worktree_path.clone(), item.head.clone());
                changed = true;
            }
            if item.prs.is_empty() {
                if item.partial {
                    continue;
                }
                if self.discovered_branch_prs.remove(&item.worktree_path).is_some() {
                    changed = true;
                }
                // Drop stale non-fork `pr_details` when this branch/detached HEAD
                // has no open branch PRs.
                if self
                    .pr_details
                    .get(&item.worktree_path)
                    .and_then(|(_, d)| d.as_ref())
                    .is_some_and(|d| {
                        !d.is_cross_repository && matches!(d.state, PrState::Open | PrState::Draft)
                    })
                {
                    self.pr_details.remove(&item.worktree_path);
                    changed = true;
                }
                // Even in truncated repositories, if the remembered PR for this
                // worktree belongs to this exact scanned branch and its repository
                // was scanned (or it is same-repository) while cached as open,
                // re-poll it so merged/closed PRs clear promptly.
                if let Some(head) = item.pushed_head.as_deref().or(item.head.as_deref())
                    && let Some(remembered) = self.worktree_pr_state(&item.worktree_path)
                {
                    let key = pr_key(&remembered.pr_url);
                    if self.pr_statuses.get(&key).and_then(|(_, d)| d.as_ref()).is_some_and(|d| {
                        let repo_was_checked = !d.is_cross_repository
                            || item.checked_repos.iter().any(|slug| {
                                slug.eq_ignore_ascii_case(&format!("{}/{}", d.owner, d.repo))
                            });
                        repo_was_checked
                            && d.head_ref_name == head
                            && matches!(d.state, DetailState::Open | DetailState::Draft)
                    }) && !self.pr_watch.get(&key).dismissed
                        && !self.pr_work.is_polling(&key)
                        && !stale_urls.contains(&key)
                    {
                        stale_urls.push(key);
                    }
                }
                continue;
            }
            let same_head_existing = self
                .discovered_branch_prs
                .get(&item.worktree_path)
                .is_some_and(|existing| existing.head == item.head && !existing.is_review_checkout);
            let effective_prs = if item.partial
                && same_head_existing
                && !item.is_review_checkout
                && let Some(existing) = self.discovered_branch_prs.get(&item.worktree_path)
            {
                // Merge confirmed PRs from surviving repositories into the
                // existing list so a partial failure neither drops cached PRs
                // from the failed repository nor hides newly discovered ones.
                let mut merged = existing.prs.clone();
                let mut seen: HashSet<String> = merged.iter().map(|pr| pr_key(&pr.url)).collect();
                for pr in &item.prs {
                    let key = pr_key(&pr.url);
                    if seen.insert(key) {
                        merged.push(pr.clone());
                    }
                }
                merged
            } else {
                item.prs.clone()
            };
            let prev = self.discovered_branch_prs.get(&item.worktree_path);
            let content_changed = prev.is_none_or(|existing| {
                existing.head != item.head
                    || existing.prs != effective_prs
                    || existing.is_review_checkout != item.is_review_checkout
            });
            self.discovered_branch_prs.insert(
                item.worktree_path.clone(),
                DiscoveredBranchPrs {
                    head: item.head.clone(),
                    scanned_at,
                    prs: effective_prs.clone(),
                    is_review_checkout: item.is_review_checkout,
                },
            );
            if content_changed {
                changed = true;
            }
            // Do NOT store a review PR checkout (`tempest/pr-…` or jj review
            // workspace) as a pushable `OpenPrState`: offering Push PR on a
            // synthetic review checkout would push to the wrong remote/branch.
            if !item.is_review_checkout {
                let primary = &effective_prs[0];
                let primary_key = pr_key(&primary.url);
                let known = self.worktree_pr_state(&item.worktree_path).map(|k| pr_key(&k.pr_url));
                let keep_known_on_partial = item.partial
                    && same_head_existing
                    && known.as_deref().is_some_and(|k| !self.pr_is_done(k));
                // This open PR belongs to the worktree's current branch; update
                // whenever no PR is remembered yet or the remembered PR differs
                // (for example after an earlier PR merged or after switching branches),
                // without overwriting a live remembered PR on a partial scan.
                if !keep_known_on_partial && known.as_deref() != Some(primary_key.as_str()) {
                    let bookmark_name =
                        (item.vcs == VcsType::Jj).then(|| item.head.clone()).flatten();
                    self.pr_details.remove(&item.worktree_path);
                    self.remember_pr(
                        &item.worktree_path,
                        OpenPrState { bookmark_name, pr_url: primary.url.clone(), linked: false },
                        cx,
                    );
                    changed = true;
                }
            }
            for pr in &effective_prs {
                let key = pr_key(&pr.url);
                if !self.pr_watch.get(&key).dismissed
                    && (!self.pr_statuses.contains_key(&key) || self.pr_is_done(&key))
                    && !self.pr_work.is_polling(&key)
                {
                    self.poll_pr_or_queue(key, cx);
                }
            }
        }
        // When a repository's non-truncated open-PR list succeeded, re-poll any
        // PR cached as open in `pr_statuses` that is no longer in the open list
        // so merged/closed PRs (including cross-repository fork PRs) leave the
        // sidebar promptly.
        if !repo_snapshots.is_empty() {
            for (url, (_, detail)) in &self.pr_statuses {
                let Some(detail) = detail.as_ref() else {
                    continue;
                };
                if !matches!(detail.state, DetailState::Open | DetailState::Draft) {
                    continue;
                }
                let Some((owner, repo, number)) = review::parse_pr_reference(url) else {
                    continue;
                };
                let slug = format!("{owner}/{repo}");
                let missing_from_open = repo_snapshots.iter().any(|(snap_slug, open_numbers)| {
                    snap_slug.eq_ignore_ascii_case(&slug) && !open_numbers.contains(&number)
                });
                if missing_from_open
                    && !self.pr_watch.get(url).dismissed
                    && !self.pr_work.is_polling(url)
                    && !stale_urls.contains(url)
                {
                    stale_urls.push(url.clone());
                }
            }
            // Drop stale non-fork open entries from `pr_details` that are no longer open.
            let stale_detail_worktrees: Vec<String> = self
                .pr_details
                .iter()
                .filter_map(|(wt, (_, detail))| {
                    let detail = detail.as_ref()?;
                    if detail.is_cross_repository
                        || !matches!(detail.state, PrState::Open | PrState::Draft)
                    {
                        return None;
                    }
                    let key = pr_key(&detail.url);
                    if self
                        .pr_statuses
                        .get(&key)
                        .and_then(|(_, d)| d.as_ref())
                        .is_some_and(|d| d.is_cross_repository)
                    {
                        return None;
                    }
                    let (owner, repo, number) = review::parse_pr_reference(&detail.url)?;
                    let slug = format!("{owner}/{repo}");
                    let missing = repo_snapshots.iter().any(|(snap_slug, open_numbers)| {
                        snap_slug.eq_ignore_ascii_case(&slug) && !open_numbers.contains(&number)
                    });
                    missing.then(|| wt.clone())
                })
                .collect();
            for wt in stale_detail_worktrees {
                self.pr_details.remove(&wt);
                changed = true;
            }
        }
        for url in stale_urls {
            self.poll_pr_or_queue(url, cx);
        }
        if changed {
            cx.notify();
        }
    }

    /// Open (including draft) pull requests known for `worktree_path`, newest
    /// / primary first, with dismissed and merged/closed pull requests excluded.
    pub(super) fn sidebar_open_prs(&self, worktree_path: &str) -> Vec<SidebarPr> {
        let mut out: Vec<SidebarPr> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        // Determine the worktree's currently checked-out branch if known, so
        // branch-scoped PRs from a previous branch (or before detaching HEAD)
        // are not shown on the new branch.
        let (has_branch_info, current_branch): (bool, Option<&str>) =
            if let Some(folder) = self.host_folders.find(worktree_path) {
                (folder.repo.is_some(), folder.branch.as_deref())
            } else if let Some(info) = self.sidebar_info.get(worktree_path) {
                (true, info.bookmark_name.as_deref())
            } else if let Some(scanned_head) = self.discovered_branch_heads.get(worktree_path) {
                (true, scanned_head.as_deref())
            } else {
                (false, None)
            };

        let expected_remote_branch: Option<&str> = current_branch.and_then(|local| {
            let local_clean = local.trim_end_matches(['*', '?']);
            match self.pushed_branches.get(worktree_path) {
                Some(pushed)
                    if pushed.name.as_deref().is_some_and(|name| {
                        is_bookmark_named(local, name.trim_end_matches(['*', '?']))
                    }) =>
                {
                    match &pushed.to {
                        PushTarget::Known { branch, .. } => branch.as_deref(),
                        PushTarget::Unknown | PushTarget::Unread => Some(local_clean),
                    }
                }
                _ => Some(local_clean),
            }
        });

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum BranchCheck {
            None,
            SameRepoOnly,
            Always,
        }

        let mut push_pr = |raw_url: &str,
                           fallback_number: u64,
                           fallback_title: &str,
                           fallback_state: Option<PrState>,
                           fallback_at: Option<Instant>,
                           check_branch: BranchCheck| {
            let key = pr_key(raw_url);
            if key.is_empty()
                || tempest_core::pr::checks::safe_http_url(&key).is_none()
                || self.pr_watch.get(&key).dismissed
                || !seen.insert(key.clone())
            {
                return;
            }
            if let Some((polled_at, Some(detail))) = self.pr_statuses.get(&key) {
                let branch_mismatch = match check_branch {
                    BranchCheck::None => false,
                    BranchCheck::SameRepoOnly => {
                        has_branch_info
                            && !detail.is_cross_repository
                            && !detail.head_ref_name.is_empty()
                            && expected_remote_branch != Some(detail.head_ref_name.as_str())
                    }
                    BranchCheck::Always => {
                        has_branch_info
                            && !detail.head_ref_name.is_empty()
                            && expected_remote_branch != Some(detail.head_ref_name.as_str())
                    }
                };
                if branch_mismatch {
                    return;
                }
                let fallback_is_fresher = fallback_at.is_some_and(|at| at > *polled_at);
                if !matches!(detail.state, DetailState::Open | DetailState::Draft) {
                    if !(fallback_is_fresher
                        && fallback_state
                            .is_some_and(|s| matches!(s, PrState::Open | PrState::Draft)))
                    {
                        return;
                    }
                } else {
                    let number = if detail.number > 0 {
                        detail.number
                    } else if fallback_number > 0 {
                        fallback_number
                    } else {
                        review::parse_pr_reference(&key).map_or(0, |(_, _, n)| n)
                    };
                    if number == 0 {
                        return;
                    }
                    let (title, is_draft) = if fallback_is_fresher
                        && let Some(fb_state) =
                            fallback_state.filter(|s| matches!(s, PrState::Open | PrState::Draft))
                    {
                        let title = if fallback_title.is_empty() {
                            detail.title.clone()
                        } else {
                            fallback_title.to_owned()
                        };
                        (title, fb_state == PrState::Draft)
                    } else {
                        let title = if detail.title.is_empty() {
                            fallback_title.to_owned()
                        } else {
                            detail.title.clone()
                        };
                        (title, detail.state == DetailState::Draft)
                    };
                    out.push(SidebarPr { number, url: key, title, is_draft });
                    return;
                }
            }
            let Some(state) = fallback_state else {
                return;
            };
            if !matches!(state, PrState::Open | PrState::Draft) {
                return;
            }
            let number = if fallback_number > 0 {
                fallback_number
            } else {
                review::parse_pr_reference(&key).map_or(0, |(_, _, n)| n)
            };
            if number == 0 {
                return;
            }
            out.push(SidebarPr {
                number,
                url: key,
                title: fallback_title.to_owned(),
                is_draft: state == PrState::Draft,
            });
        };

        // 1. Open PRs discovered directly from GitHub for the worktree's current branch.
        if let Some(discovered) = self.discovered_branch_prs.get(worktree_path) {
            let branch_matches = match (&discovered.head, has_branch_info) {
                (Some(scanned_head), true) => current_branch == Some(scanned_head.as_str()),
                (None, true) if discovered.is_review_checkout => current_branch.is_none(),
                _ => true,
            };
            if branch_matches {
                for pr in &discovered.prs {
                    push_pr(
                        &pr.url,
                        pr.number,
                        &pr.title,
                        Some(pr.state),
                        Some(discovered.scanned_at),
                        BranchCheck::None,
                    );
                }
            }
        }

        // 2. Detail fetched for the selected worktree's current branch.
        if let Some((fetched_at, Some(detail))) = self.pr_details.get(worktree_path) {
            let branch_matches = !has_branch_info
                || detail.is_cross_repository
                || (current_branch.is_some()
                    && (detail.head_ref_name.is_empty()
                        || Some(detail.head_ref_name.as_str()) == expected_remote_branch));
            if branch_matches {
                push_pr(
                    &detail.url,
                    detail.number,
                    &detail.title,
                    Some(detail.state),
                    Some(*fetched_at),
                    BranchCheck::SameRepoOnly,
                );
            }
        }

        // 3. Remembered PR (if it still belongs to the worktree's current branch)
        //    and PRs discovered from agent transcripts / Session panel whose
        //    GitHub status in `pr_statuses` is confirmed open or draft.
        if let Some(remembered) = self.worktree_pr_state(worktree_path) {
            let check =
                if remembered.linked { BranchCheck::SameRepoOnly } else { BranchCheck::Always };
            push_pr(&remembered.pr_url, 0, "", None, None, check);
        }
        for raw in self.panel_prs.get(worktree_path).into_iter().flatten().map(String::as_str) {
            push_pr(raw, 0, "", None, None, BranchCheck::None);
        }

        out
    }

    fn is_known_worktree(&self, path: &str) -> bool {
        self.trees.contains_key(path)
            || self.windows.iter().any(|w| w.worktree.as_deref() == Some(path))
            || self.worktrees.values().flatten().any(|wt| wt.path == path)
            || self.host_folders.folders.iter().any(|f| f.worktree_path() == path)
            || self.hosted.values().any(|h| h.worktree == path)
    }

    /// Pull requests known for any worktree (including unfocused ones and
    /// windows without a visible Session panel) that have not been dismissed or
    /// finished yet, so background polling discovers their status and applies
    /// PR defaults without waiting for focus.
    fn background_known_prs(&self) -> Vec<String> {
        let mut urls = Vec::new();
        let mut consider = |raw: &str| {
            let url = pr_key(raw);
            if url.is_empty() || urls.contains(&url) {
                return;
            }
            if self.pr_watch.prs.get(&url).is_some_and(|w| w.dismissed || w.finished) {
                return;
            }
            urls.push(url);
        };

        for wt in self
            .trees
            .keys()
            .map(String::as_str)
            .chain(self.windows.iter().filter_map(|w| w.worktree.as_deref()))
            .chain(self.worktrees.values().flatten().map(|w| w.path.as_str()))
            .chain(self.hosted.values().map(|h| h.worktree.as_str()))
            .chain(self.discovered_pr_states.keys().map(String::as_str))
        {
            if let Some(known) = self.worktree_pr_state(wt) {
                consider(&known.pr_url);
            }
        }
        for folder in &self.host_folders.folders {
            let wt = folder.worktree_path();
            if !wt.is_empty()
                && let Some(known) = self.worktree_pr_state(&wt)
            {
                consider(&known.pr_url);
            }
        }
        for listed in self.panel_prs.values() {
            for url in listed {
                consider(url);
            }
        }
        for discovered in self.discovered_branch_prs.values() {
            for pr in &discovered.prs {
                consider(&pr.url);
            }
        }
        urls
    }

    /// Record manual check-send receipts safely even before `pr-watch.json`
    /// finishes loading on startup.
    pub(super) fn record_manual_check_runs(
        &mut self,
        pr_key: &str,
        run_keys: &[String],
        cx: &mut Context<Self>,
    ) {
        if run_keys.is_empty() {
            return;
        }
        if !self.pr_work.loaded {
            self.pr_work.pending_ops.push(PendingWatchOp::Pr {
                url: pr_key.to_owned(),
                op: PreloadWatchOp::RecordManualCheckRuns(run_keys.to_vec()),
            });
            self.pr_work.save_again = true;
            return;
        }
        self.pr_watch.entry(pr_key).record_manual_check_runs(run_keys);
        self.save_pr_watch(cx);
    }

    /// Effective [`Watch`] for `pr_key`, including any pre-load queued ops.
    pub(super) fn effective_pr_watch(&self, pr_key: &str) -> Watch {
        let mut watch = self.pr_watch.get(pr_key);
        if !self.pr_work.loaded {
            for event in &self.pr_work.pending_ops {
                match event {
                    PendingWatchOp::Pr { url, op } if url == pr_key => {
                        apply_preload_watch_op(&mut watch, op);
                    }
                    PendingWatchOp::ForgetWorktree(path) => {
                        unbind_watch_from_worktree(&mut watch, path);
                    }
                    _ => {}
                }
            }
        }
        watch
    }

    /// The pull requests the Session panel lists for every visible window
    /// that currently shows its panel: those shown, then those behind
    /// "Show more".
    fn visible_panel_prs(&self, cx: &gpui_kit::App) -> (Vec<String>, Vec<String>) {
        let mut shown = Vec::new();
        let mut rest = Vec::new();
        for record in &self.windows {
            let Some(view) = record.view.upgrade() else {
                continue;
            };
            let v = view.read(cx);
            if !v.session_panel_visible || v.is_window_covered() {
                continue;
            }
            let Some(path) = v.selected.as_deref() else {
                continue;
            };
            let known = self.worktree_pr_state(path);
            let mut urls: Vec<String> = Vec::new();
            // Prefer the active agent tab's exact PR list from SessionPanel so
            // PRs from other tabs in the same worktree never push visible PRs
            // past `PRS_SHOWN`.
            let panel_listed =
                v.session_panel.as_ref().and_then(|panel| panel.read(cx).listed_pr_urls_for(path));
            let listed: &[String] = match panel_listed.as_deref() {
                Some(urls) => urls,
                None => self.panel_prs.get(path).map(Vec::as_slice).unwrap_or(&[]),
            };
            for url in known.map(|known| &known.pr_url).into_iter().chain(listed) {
                let url = pr_key(url);
                if !urls.contains(&url) && !self.pr_watch.get(&url).dismissed {
                    urls.push(url);
                }
            }
            let tail = urls.split_off(urls.len().min(PRS_SHOWN));
            for url in urls {
                if !shown.contains(&url) {
                    shown.push(url);
                }
            }
            for url in tail {
                if !shown.contains(&url) && !rest.contains(&url) {
                    rest.push(url);
                }
            }
        }
        (shown, rest)
    }

    pub(super) fn poll_prs(&mut self, cx: &mut Context<Self>) {
        let (shown, rest) = self.visible_panel_prs(cx);
        let watched: Vec<String> = self
            .pr_watch
            .prs
            .iter()
            .filter(|(_, watch)| watch.is_active())
            .map(|(url, _)| url.clone())
            .collect();
        let background = self.background_known_prs();
        let pending_merges: Vec<String> =
            self.pr_work.pending_merge_confirm.iter().cloned().collect();
        let mut due: Vec<String> = Vec::new();
        let defaults_on = self.config.pr_defaults.as_ref().is_some_and(PrDefaultsConfig::any_on);
        for url in
            shown.iter().chain(&rest).chain(&watched).chain(&background).chain(&pending_merges)
        {
            // Coalesce periodic polls while one is already in flight so a slow
            // fetch finishes instead of being repeatedly superseded.
            if due.contains(url) || self.pr_work.is_polling(url) {
                continue;
            }
            let on_show = shown.contains(url);
            let awaiting_merge = self.pr_work.pending_merge_confirm.contains(url);
            let watch = self.pr_watch.prs.get(url);
            let needs_initial_poll = !watch.is_some_and(|w| w.dismissed || w.finished)
                && (self.pr_statuses.get(url).and_then(|(_, detail)| detail.as_ref()).is_none()
                    || (self.pr_viewer.is_none()
                        && defaults_on
                        && !self.pr_is_done(url)
                        && watch.is_none_or(Watch::is_receipt_only)
                        && self.pr_defaults_worktree_path(url).is_some()));
            let has_fast_unknown_retry = (watch.is_some_and(Watch::is_active) || on_show)
                && self.pr_statuses.get(url).and_then(|(_, d)| d.as_ref()).is_some_and(|d| {
                    matches!(d.state, DetailState::Open | DetailState::Draft)
                        && d.mergeable == Mergeable::Unknown
                })
                && self.pr_work.unknown_mergeable_polls.get(url).copied().unwrap_or(0)
                    <= MAX_FAST_UNKNOWN_POLLS;
            let every = if has_fast_unknown_retry {
                Some(UNKNOWN_MERGEABLE_EVERY)
            } else if watch.is_some_and(Watch::is_active)
                || (awaiting_merge && !self.pr_is_done(url))
            {
                Some(if on_show { SELECTED_EVERY } else { WATCHED_EVERY })
            } else if on_show && !self.pr_is_done(url) {
                Some(SELECTED_EVERY)
            } else if needs_initial_poll {
                // Retry a failed first poll (or a poll that could not resolve
                // the signed-in viewer for PR defaults) on the backoff cadence.
                Some(UNREADABLE_EVERY)
            } else if !watch.is_some_and(|w| w.dismissed || w.finished)
                && self
                    .pr_statuses
                    .get(url)
                    .and_then(|(_, d)| d.as_ref())
                    .is_some_and(|d| matches!(d.state, DetailState::Open | DetailState::Draft))
            {
                // Keep unwatched open PRs (including linked fork PRs and PRs in
                // truncated repositories) from staying stuck open forever.
                Some(BACKGROUND_OPEN_EVERY)
            } else {
                // Done or dismissed: no further background polls needed.
                None
            };
            let every = every.map(|every| {
                if self.pr_work.unreadable.contains(url) {
                    every.max(UNREADABLE_EVERY)
                } else {
                    every
                }
            });
            let is_due = match (self.pr_statuses.get(url), every) {
                (None, _) => true,
                (Some((at, _)), Some(every)) => at.elapsed() >= every,
                (Some(_), None) => false,
            };
            if is_due {
                due.push(url.clone());
            }
        }
        for url in due {
            self.poll_pr(url, cx);
        }
    }

    /// Ask GitHub about one pull request now, and act on the answer.
    pub(super) fn poll_pr(&mut self, url: String, cx: &mut Context<Self>) {
        let url = pr_key(&url);
        let Some((owner, repo, number)) = review::parse_pr_reference(&url) else {
            return;
        };
        // Marked as asked, so that the next tick does not ask again meanwhile.
        let known = self.pr_statuses.get(&url).and_then(|(_, detail)| detail.clone());
        self.pr_statuses.insert(url.clone(), (Instant::now(), known));
        let seq = self.pr_work.start_poll(&url);
        let with_feedback = self.pr_watch.get(&url).auto_fix;
        let viewer = self.pr_viewer.clone();
        let tools = self.pr_tools();
        cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_executor()
                .spawn(async move {
                    // Who is signed in is asked once, not at every poll.
                    let viewer = viewer.or_else(|| review::viewer_login(&tools));
                    let fetched = watch::fetch(&tools, &owner, &repo, number, with_feedback);
                    (viewer, fetched)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let (viewer, fetched) = fetched;
                if viewer.is_some() {
                    this.pr_viewer = viewer;
                }
                if !this.pr_work.finish_poll(&url, seq) {
                    return;
                }
                // On a failure what was known stays shown, and it is asked
                // about less often.
                match fetched {
                    Ok((detail, feedback)) => {
                        let was_previously_open =
                            this.pr_statuses.get(&url).and_then(|(_, d)| d.as_ref()).is_some_and(
                                |d| matches!(d.state, DetailState::Open | DetailState::Draft),
                            );
                        this.record_unknown_mergeable_count(&url, &detail);
                        this.pr_work.unreadable.remove(&url);
                        this.pr_statuses
                            .insert(url.clone(), (Instant::now(), Some(detail.clone())));
                        match detail.state {
                            DetailState::Merged => {
                                let merge_requested =
                                    this.pr_work.pending_merge_confirm.remove(&url);
                                if (merge_requested || was_previously_open)
                                    && this.pr_work.merged_siblings_polled.insert(url.clone())
                                {
                                    this.poll_sibling_open_prs(
                                        &detail.owner,
                                        &detail.repo,
                                        detail.number,
                                        cx,
                                    );
                                }
                            }
                            DetailState::Closed => {
                                this.pr_work.pending_merge_confirm.remove(&url);
                            }
                            DetailState::Open | DetailState::Draft => {
                                this.pr_work.merged_siblings_polled.remove(&url);
                            }
                        }
                        if !this.pr_work.loaded {
                            if this.pr_watch.prs.get(&url).is_some_and(Watch::is_active)
                                || this
                                    .config
                                    .pr_defaults
                                    .as_ref()
                                    .is_some_and(PrDefaultsConfig::any_on)
                            {
                                this.pr_work.poll_after_load.insert(url.clone());
                            }
                            cx.notify();
                            return;
                        }
                        this.let_go_of_others_prs(cx);
                        let newly_enabled_auto_fix = this.apply_pr_defaults(&url, &detail, cx);
                        if newly_enabled_auto_fix
                            && feedback.is_none()
                            && matches!(detail.state, DetailState::Open | DetailState::Draft)
                        {
                            // Auto-fix was just turned on by PR defaults, so
                            // this first poll ran without review feedback; ask
                            // again right away with feedback included so
                            // conflicts, failing checks, and review comments
                            // are all acted on together immediately.
                            this.poll_pr(url, cx);
                        } else {
                            this.act_on_pr(&url, &detail, feedback.as_ref(), cx);
                        }
                    }
                    Err(_) => {
                        this.pr_work.unreadable.insert(url.clone());
                        let known =
                            this.pr_statuses.get(&url).and_then(|(_, detail)| detail.clone());
                        this.pr_statuses.insert(url.clone(), (Instant::now(), known));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn record_unknown_mergeable_count(&mut self, url: &str, detail: &Detail) {
        if matches!(detail.state, DetailState::Open | DetailState::Draft)
            && detail.mergeable == Mergeable::Unknown
        {
            *self.pr_work.unknown_mergeable_polls.entry(url.to_owned()).or_insert(0) += 1;
        } else {
            self.pr_work.unknown_mergeable_polls.remove(url);
        }
    }

    /// Notice an actionable status change observed by PR Review (such as a
    /// newly seen merge conflict or terminal state on a watched/worktree PR) by
    /// routing through the sequenced [`Self::poll_pr`] pipeline so older PR
    /// Review snapshots never overwrite newer watch polls or bypass review
    /// feedback fetches.
    pub(super) fn on_pr_detail_observed(&mut self, detail: Detail, cx: &mut Context<Self>) {
        let raw_url = if detail.url.is_empty() {
            format!("https://github.com/{}/{}/pull/{}", detail.owner, detail.repo, detail.number)
        } else {
            detail.url.clone()
        };
        let url = pr_key(&raw_url);
        if url.is_empty() || self.pr_watch.get(&url).dismissed {
            return;
        }
        let is_watched = self.pr_watch.prs.get(&url).is_some_and(Watch::is_active);
        let is_known_worktree_pr =
            self.pr_worktree_path(&url).is_some() || self.has_review_checkout_pr(&url);
        if !is_watched && !is_known_worktree_pr {
            return;
        }
        let cached = self.pr_statuses.get(&url).and_then(|(_, d)| d.as_ref());
        let needs_poll = match cached {
            None => !self.pr_work.is_polling(&url),
            Some(prev) => {
                let new_conflict = detail.mergeable == Mergeable::Conflicting
                    && !(prev.mergeable == Mergeable::Conflicting
                        && prev.head_ref_oid == detail.head_ref_oid
                        && prev.base_ref_name == detail.base_ref_name);
                let newly_closed_or_merged =
                    matches!(detail.state, DetailState::Merged | DetailState::Closed)
                        && matches!(prev.state, DetailState::Open | DetailState::Draft);
                new_conflict || newly_closed_or_merged
            }
        };
        if needs_poll {
            self.pr_work.unknown_mergeable_polls.remove(&url);
            self.poll_pr_or_queue(url, cx);
        }
    }

    /// Record that `gh pr merge` succeeded for `owner/repo#merged_number` and
    /// poll it immediately; once GitHub confirms `DetailState::Merged` (whether
    /// immediately or after a merge queue), [`Self::poll_sibling_open_prs`]
    /// re-polls sibling open pull requests in the same repository.
    pub(super) fn on_pr_merge_requested(
        &mut self,
        owner: &str,
        repo: &str,
        merged_number: u64,
        cx: &mut Context<Self>,
    ) {
        let merged_url = pr_key(&format!("https://github.com/{owner}/{repo}/pull/{merged_number}"));
        if merged_url.is_empty() {
            return;
        }
        self.pr_work.pending_merge_confirm.insert(merged_url.clone());
        if self.pr_work.loaded {
            self.poll_pr(merged_url, cx);
        } else {
            self.pr_work.poll_after_load.insert(merged_url);
        }
    }

    /// Re-poll sibling open pull requests in `owner/repo` right after
    /// `merged_number` is confirmed merged, superseding any pre-merge in-flight
    /// polls so newly created merge conflicts are detected immediately.
    fn poll_sibling_open_prs(
        &mut self,
        owner: &str,
        repo: &str,
        merged_number: u64,
        cx: &mut Context<Self>,
    ) {
        let merged_url = pr_key(&format!("https://github.com/{owner}/{repo}/pull/{merged_number}"));
        let mut siblings: Vec<String> = Vec::new();
        let mut consider = |candidate: &str| {
            let key = pr_key(candidate);
            if key.is_empty() || key == merged_url || siblings.contains(&key) {
                return;
            }
            let Some((c_owner, c_repo, c_num)) = review::parse_pr_reference(&key) else {
                return;
            };
            if c_num == merged_number
                || !c_owner.eq_ignore_ascii_case(owner)
                || !c_repo.eq_ignore_ascii_case(repo)
            {
                return;
            }
            siblings.push(key);
        };
        for (url, watch) in &self.pr_watch.prs {
            if watch.is_active() {
                consider(url);
            }
        }
        for (url, (_, detail)) in &self.pr_statuses {
            if detail
                .as_ref()
                .is_none_or(|d| matches!(d.state, DetailState::Open | DetailState::Draft))
            {
                consider(url);
            }
        }
        for url in self.background_known_prs() {
            consider(&url);
        }
        for sibling in siblings {
            if self.pr_watch.get(&sibling).dismissed || self.pr_is_done(&sibling) {
                continue;
            }
            self.pr_work.unknown_mergeable_polls.remove(&sibling);
            self.poll_pr_or_queue(sibling, cx);
        }
    }

    /// Immediately poll `owner/repo#number` (superseding any pre-conflict poll)
    /// when `gh pr merge` fails with a git merge conflict.
    pub(super) fn on_pr_merge_conflict(
        &mut self,
        owner: &str,
        repo: &str,
        number: u64,
        cx: &mut Context<Self>,
    ) {
        let url = pr_key(&format!("https://github.com/{owner}/{repo}/pull/{number}"));
        if self.pr_watch.get(&url).dismissed {
            return;
        }
        self.pr_work.unknown_mergeable_polls.remove(&url);
        self.poll_pr_or_queue(url, cx);
        cx.notify();
    }

    /// Watch a pull request seen for the first time as Settings → Agents
    /// → Pull requests says, if it is a new one of the user's own that a
    /// session in a worktree opened (or that was explicitly opened/linked in
    /// Tempest). Pull requests found solely by a worktree's branch do not get
    /// defaults. Returns `true` when defaults newly enabled auto-fix for `url`.
    pub(super) fn apply_pr_defaults(
        &mut self,
        url: &str,
        detail: &Detail,
        cx: &mut Context<Self>,
    ) -> bool {
        // Once chosen for, or dismissed, it is left as it is. A receipt-only
        // entry from a manual check send is NOT an explicit watch choice, so
        // defaults still apply while keeping the manual receipts.
        let existing_receipts = match self.pr_watch.prs.get(url) {
            Some(existing) if !existing.is_receipt_only() => return false,
            Some(existing) => Some(existing.manually_sent_check_runs.clone()),
            None => None,
        };
        if !self.pr_work.loaded {
            return false;
        }
        let Some(defaults) = self.config.pr_defaults.as_ref() else {
            return false;
        };
        if !watch::takes_defaults(defaults, detail, self.pr_viewer.as_deref()) {
            return false;
        }
        // Defaults apply only to pull requests known to have been opened by a
        // session in a worktree or explicitly opened/linked in Tempest — never
        // to pull requests found only by matching a worktree's branch.
        let Some(worktree) = self.pr_defaults_worktree_path(url) else {
            return false;
        };
        let key = pr_key(url);
        // Nor one that is, or may turn out to be, another repository's.
        match self.pr_standing(&worktree, &key, detail) {
            PrStanding::Its => {}
            PrStanding::NotYetKnown => {
                self.resolve_renamed_fork_candidates_for(&worktree, detail, cx);
                return false;
            }
            PrStanding::Anothers => return false,
        }
        let has_origin_for_worktree = self
            .pr_work
            .pr_origin_agent
            .get(&key)
            .is_some_and(|(origin_wt, _)| origin_wt == &worktree);
        let agent = self.pr_agent_terminal(url, &worktree);
        let mut watch = Watch::from_defaults(defaults, agent, Some(worktree), iso8601(now_ms()));
        if let Some(receipts) = existing_receipts {
            watch.manually_sent_check_runs = receipts;
        }
        let enabled_auto_fix = watch.auto_fix;
        if enabled_auto_fix {
            self.pr_work.bump_fix_generation(url);
        }
        if watch.auto_fix || watch.merge_when_ready {
            if !has_origin_for_worktree {
                self.pr_work.auto_assigned_agent.insert(key);
            } else {
                self.pr_work.auto_assigned_agent.remove(&key);
            }
        }
        self.pr_watch.prs.insert(url.to_owned(), watch);
        self.save_pr_watch(cx);
        enabled_auto_fix
    }

    /// The worktree known to have opened (or explicitly linked) `url`, eligible
    /// for Settings → Agents → New pull requests defaults. Returns `None` for
    /// pull requests discovered solely by matching a worktree's branch.
    fn pr_defaults_worktree_path(&self, url: &str) -> Option<String> {
        let key = pr_key(url);
        let find_worktree = |matches: &dyn Fn(&str) -> bool| -> Option<String> {
            if let Some(found) = self
                .trees
                .keys()
                .map(String::as_str)
                .chain(self.windows.iter().filter_map(|w| w.worktree.as_deref()))
                .chain(self.worktrees.values().flatten().map(|w| w.path.as_str()))
                .chain(self.hosted.values().map(|h| h.worktree.as_str()))
                .chain(self.panel_prs.keys().map(String::as_str))
                .chain(self.discovered_pr_states.keys().map(String::as_str))
                .find(|path| !path.is_empty() && self.is_known_worktree(path) && matches(path))
            {
                return Some(found.to_owned());
            }
            self.host_folders
                .folders
                .iter()
                .map(|f| f.worktree_path())
                .find(|path| !path.is_empty() && self.is_known_worktree(path) && matches(path))
        };

        // 1. Explicitly opened via Tempest's Create Pull Request dialog or
        //    explicitly linked via Link Existing Pull Request (`linked: true`).
        if let Some(found) = find_worktree(&|path| {
            self.worktree_pr_state(path)
                .is_some_and(|known| known.linked && pr_key(&known.pr_url) == key)
        }) {
            return Some(found);
        }

        // 2. Session whose transcript recorded creating this pull request.
        if let Some((wt, _)) = self.pr_work.pr_origin_agent.get(&key)
            && self.is_known_worktree(wt)
        {
            return Some(wt.clone());
        }

        // 3. Any known worktree whose session(s) recorded creating this pull request.
        find_worktree(&|path| {
            self.panel_prs
                .get(path)
                .is_some_and(|urls| urls.iter().any(|listed| pr_key(listed) == key))
        })
    }

    /// The worktree a pull request is known to be from (whether currently
    /// focused, hydrated in `self.trees`, or in the background). Prefers the
    /// worktree whose own branch/remembered PR matches `url` ahead of any
    /// transcript mention in another worktree.
    pub(super) fn pr_worktree_path(&self, url: &str) -> Option<String> {
        self.pr_worktree_path_for_detail(url, None)
    }

    fn pr_worktree_path_for_detail(&self, url: &str, detail: Option<&Detail>) -> Option<String> {
        let key = pr_key(url);
        let find_worktree = |matches: &dyn Fn(&str) -> bool| -> Option<String> {
            if let Some(found) = self
                .trees
                .keys()
                .map(String::as_str)
                .chain(self.windows.iter().filter_map(|w| w.worktree.as_deref()))
                .chain(self.worktrees.values().flatten().map(|w| w.path.as_str()))
                .chain(self.hosted.values().map(|h| h.worktree.as_str()))
                .chain(self.panel_prs.keys().map(String::as_str))
                .chain(self.discovered_pr_states.keys().map(String::as_str))
                .chain(self.discovered_branch_prs.keys().map(String::as_str))
                .find(|path| !path.is_empty() && matches(path))
            {
                return Some(found.to_owned());
            }
            self.host_folders
                .folders
                .iter()
                .map(|f| f.worktree_path())
                .find(|path| !path.is_empty() && matches(path))
        };

        // 1. Authoritative: the worktree whose branch / remembered PR owns `url`.
        if let Some(found) = find_worktree(&|path| {
            self.worktree_pr_state(path).is_some_and(|known| pr_key(&known.pr_url) == key)
                || self.discovered_branch_prs.get(path).is_some_and(|discovered| {
                    !discovered.is_review_checkout
                        && discovered.prs.iter().any(|pr| pr_key(&pr.url) == key)
                })
        }) {
            return Some(found);
        }

        // 2. If GitHub's detail gives a same-repository head branch and a
        // single known worktree (local or on an SSH host) of that repository
        // pushes to that exact remote branch, prefer it ahead of any transcript
        // mention from another worktree. Another repository can have a branch
        // of the same name, also one this has as a remote: the original of a
        // fork. Wait while any connected host has not completed its initial
        // branch probe so a local worktree is not prematurely chosen as unique.
        if let Some(detail) = detail
            && !detail.is_cross_repository
            && !detail.head_ref_name.is_empty()
        {
            let any_host_probe_pending = self
                .host_folders
                .folders
                .iter()
                .any(|folder| self.host_branch_probe_pending(&folder.machine));
            if !any_host_probe_pending {
                let slug = format!("{}/{}", detail.owner, detail.repo).to_lowercase();
                let branch_matches: Vec<&str> = self
                    .pushed_branches
                    .iter()
                    .filter(|(path, pushed)| {
                        if !self.is_known_worktree(path) {
                            return false;
                        }
                        if !pushed.to.matches_branch(&slug, &detail.head_ref_name) {
                            return false;
                        }
                        // If sidebar_info has a bookmark name, make sure it still
                        // agrees with the local branch `pushed` was read for.
                        match (
                            self.sidebar_info
                                .get(path.as_str())
                                .and_then(|i| i.bookmark_name.as_deref()),
                            pushed.name.as_deref(),
                        ) {
                            (Some(shown), Some(local)) => {
                                is_bookmark_named(shown, local.trim_end_matches(['*', '?']))
                            }
                            (None, Some(_)) => true,
                            _ => false,
                        }
                    })
                    .map(|(path, _)| path.as_str())
                    .collect();
                if branch_matches.len() == 1 {
                    return Some(branch_matches[0].to_owned());
                }
            }
        }

        // 3. Transcript origin agent (when no worktree's own PR state or branch matches).
        if let Some((wt, _)) = self.pr_work.pr_origin_agent.get(&key)
            && self.is_known_worktree(wt)
        {
            return Some(wt.clone());
        }

        // 4. Fallback: any worktree whose session listed `url`.
        find_worktree(&|path| {
            self.panel_prs
                .get(path)
                .is_some_and(|urls| urls.iter().any(|listed| pr_key(listed) == key))
        })
    }

    /// Whether `worktree_path` currently has an open tab (hydrated, detached,
    /// or persisted) holding `terminal_id`.
    fn worktree_has_tab_terminal(&self, worktree_path: &str, terminal_id: &str) -> bool {
        let detached = self
            .windows
            .iter()
            .filter(|w| w.worktree.as_deref() == Some(worktree_path))
            .filter_map(|w| w.detached_tree.as_ref());
        let pending = self
            .pending_detached_trees
            .values()
            .filter(|p| p.worktree == worktree_path)
            .map(|p| &p.tree);
        if self
            .trees
            .get(worktree_path)
            .into_iter()
            .chain(detached)
            .chain(pending)
            .flat_map(|tree| tree.all_panes())
            .flat_map(|pane| &pane.tabs)
            .any(|tab| tab.terminal_id.as_deref() == Some(terminal_id))
        {
            return true;
        }
        if !self.trees.contains_key(worktree_path)
            && let Some(state) = self.session.as_ref().and_then(|s| s.pane_state(worktree_path))
        {
            return state.tabs().iter().any(|tab| tab.terminal_id.as_deref() == Some(terminal_id));
        }
        false
    }

    fn worktree_tab_agents(&self, worktree_path: &str) -> (Vec<String>, Vec<String>) {
        let detached = self
            .windows
            .iter()
            .filter(|window| window.worktree.as_deref() == Some(worktree_path))
            .filter_map(|window| window.detached_tree.as_ref());
        let pending = self
            .pending_detached_trees
            .values()
            .filter(|pending| pending.worktree == worktree_path)
            .map(|pending| &pending.tree);
        let tab_agents: Vec<String> = self
            .trees
            .get(worktree_path)
            .into_iter()
            .chain(detached)
            .chain(pending)
            .flat_map(|tree| tree.all_panes())
            .flat_map(|pane| &pane.tabs)
            .filter(|tab| tab.kind.is_agent())
            .filter_map(|tab| tab.terminal_id.clone())
            .collect();
        let persisted: Vec<String> = self
            .session
            .as_ref()
            .and_then(|s| s.pane_state(worktree_path))
            .map(|state| {
                state
                    .tabs()
                    .iter()
                    .filter(|tab| AgentKind::parse(&tab.kind).is_some())
                    .filter_map(|tab| tab.terminal_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        (tab_agents, persisted)
    }

    /// A live hosted agent terminal in `worktree_path`, preferring the
    /// originating transcript agent, then live hydrated/persisted tabs, then
    /// the oldest live hosted agent in that worktree.
    fn live_hosted_agent_terminal(&self, url: &str, worktree_path: &str) -> Option<String> {
        let key = pr_key(url);
        if let Some((wt, tid)) = self.pr_work.pr_origin_agent.get(&key)
            && wt == worktree_path
            && self.hosted.contains_key(tid)
        {
            return Some(tid.clone());
        }
        let (tab_agents, persisted) = self.worktree_tab_agents(worktree_path);
        if let Some(live) = tab_agents.iter().find(|tid| self.hosted.contains_key(*tid)) {
            return Some(live.clone());
        }
        if let Some(live) = persisted.iter().find(|tid| self.hosted.contains_key(*tid)) {
            return Some(live.clone());
        }
        self.hosted
            .iter()
            .filter(|(_, h)| h.worktree == worktree_path && AgentKind::parse(&h.kind).is_some())
            .min_by(|(id_a, a), (id_b, b)| {
                a.created_ms.cmp(&b.created_ms).then_with(|| id_a.cmp(id_b))
            })
            .map(|(id, _)| id.clone())
    }

    /// Like [`Self::live_hosted_agent_terminal`], skipping any agent IDs in
    /// `excluded` and requiring each candidate to be safely pinnable via
    /// [`Self::pin_hosted_target`].
    fn live_hosted_agent_terminal_excluding(
        &self,
        url: &str,
        worktree_path: &str,
        excluded: Option<&HashSet<String>>,
    ) -> Option<String> {
        let key = pr_key(url);
        let is_eligible = |tid: &str| {
            !excluded.is_some_and(|set| set.contains(tid))
                && self.pin_hosted_target(tid, Some(worktree_path)).is_some()
        };
        if let Some((wt, tid)) = self.pr_work.pr_origin_agent.get(&key)
            && wt == worktree_path
            && is_eligible(tid)
        {
            return Some(tid.clone());
        }
        let (tab_agents, persisted) = self.worktree_tab_agents(worktree_path);
        if let Some(live) = tab_agents.iter().find(|tid| is_eligible(tid)) {
            return Some(live.clone());
        }
        if let Some(live) = persisted.iter().find(|tid| is_eligible(tid)) {
            return Some(live.clone());
        }
        self.hosted
            .iter()
            .filter(|(id, _)| is_eligible(id))
            .min_by(|(id_a, a), (id_b, b)| {
                a.created_ms.cmp(&b.created_ms).then_with(|| id_a.cmp(id_b))
            })
            .map(|(id, _)| id.clone())
    }

    /// The agent auto-fix tells for a worktree's pull request: preferring the
    /// agent whose transcript opened it, else a live agent tab in the
    /// worktree's layout (primary, detached, or persisted), else a live hosted
    /// agent in that worktree, falling back to non-live layout tabs only when
    /// no live hosted agent is running in the worktree.
    fn pr_agent_terminal(&self, url: &str, worktree_path: &str) -> Option<String> {
        // Always check ALL live hosted candidates before falling back to any
        // dead/stopped tab in the layout.
        if let Some(live) = self.live_hosted_agent_terminal(url, worktree_path) {
            return Some(live);
        }
        let key = pr_key(url);
        if let Some((wt, tid)) = self.pr_work.pr_origin_agent.get(&key)
            && wt == worktree_path
        {
            return Some(tid.clone());
        }
        let (tab_agents, persisted) = self.worktree_tab_agents(worktree_path);
        tab_agents.into_iter().next().or_else(|| persisted.into_iter().next())
    }

    pub(super) fn act_on_pr(
        &mut self,
        url: &str,
        detail: &Detail,
        feedback: Option<&Feedback>,
        cx: &mut Context<Self>,
    ) {
        let canonical = pr_key(url);
        let url = canonical.as_str();
        if !self.pr_work.loaded {
            // Gate automated actions until `pr-watch.json` finishes loading and
            // replaying queued options so saved receipts are never missed and
            // automatic deliveries cannot be overwritten by the initial load.
            if self.pr_watch.prs.get(url).is_some_and(Watch::is_active) {
                self.pr_work.poll_after_load.insert(url.to_owned());
            }
            return;
        }
        if !self.pr_watch.prs.get(url).is_some_and(Watch::is_active) {
            return;
        }
        // Hold terminal-state handling while Tempest's own `gh pr merge` or an
        // auto-merge session notification is in flight so a concurrent poll
        // cannot finish or archive the watch before `auto_merged_head` is
        // recorded or before the notification completes.
        if matches!(detail.state, DetailState::Merged | DetailState::Closed)
            && (self.pr_work.merging.contains(url) || self.pr_work.notifying_merged.contains(url))
        {
            return;
        }
        // Whose it is comes first: what is said to an agent cannot be taken back.
        // It is asked about again shortly.
        if let Some(path) = self.pr_watch.get(url).worktree_path.clone()
            && self.pr_standing(&path, url, detail) == PrStanding::NotYetKnown
        {
            self.resolve_renamed_fork_candidates_for(&path, detail, cx);
            return;
        }
        if detail.mergeable == Mergeable::Conflicting {
            self.pr_work.merge_failures.remove(url);
        }
        let viewer = self.pr_viewer.clone();
        let watch = self.pr_watch.entry(url);
        let before = watch.clone();
        let actions = watch::decide(watch, detail, feedback, viewer.as_deref(), now_ms());
        let watch = watch.clone();
        if watch != before {
            self.save_pr_watch(cx);
        }
        if watch.finished || matches!(detail.state, DetailState::Merged | DetailState::Closed) {
            self.pr_work.bump_close_generation(url);
            self.pr_work.fix_trouble.remove(url);
            self.clear_pr_auto_fix_notice(url);
        }
        let mut tells = Vec::new();
        for action in actions {
            match action {
                Action::Tell { message, delivery } => tells.push((message, delivery)),
                Action::NotifyMerged { message } => {
                    self.notify_agent_merged(url, &watch, detail, message, cx);
                }
                Action::Merge { head_oid } => self.merge_when_ready(url, detail, head_oid, cx),
                Action::Archive { delete_branch } => {
                    if self.pr_work.archiving.insert(url.to_owned()) {
                        self.auto_archive(url, &watch, detail, delete_branch, cx)
                    }
                }
            }
        }
        // Defer any check-failure tell whose check runs are currently claimed by
        // an in-flight manual send (or another send) in `AppCore::pr_checks_sending`.
        let tells: Vec<(String, Delivery)> = tells
            .into_iter()
            .filter(|(_, delivery)| {
                !delivery
                    .check_runs
                    .iter()
                    .any(|rk| self.pr_checks_sending.contains(&check_send_lock_key(url, rk)))
            })
            .collect();
        // While a message for this auto-fix activation is on its way, the same
        // news is not sent again.
        if !tells.is_empty()
            && let Some(token) = self.pr_work.start_tell(url)
        {
            let lock_keys: Vec<String> = tells
                .iter()
                .flat_map(|(_, d)| d.check_runs.iter())
                .map(|rk| check_send_lock_key(url, rk))
                .collect();
            for k in &lock_keys {
                self.pr_checks_sending.insert(k.clone());
            }
            self.tell_agent(url, &watch, token, tells, lock_keys, cx);
        }
    }

    /// Write `pr-watch.json` on a background thread, one write at a time.
    pub(super) fn save_pr_watch(&mut self, cx: &mut Context<Self>) {
        self.pr_work.save_gen += 1;
        self.pump_pr_watch_save(cx);
    }

    /// Persist the current `pr-watch.json` snapshot through the single-writer
    /// queue and resolve once a write covering this revision has finished on
    /// disk (`true` = succeeded, `false` = I/O error).
    fn save_pr_watch_flushed(
        &mut self,
        cx: &mut Context<Self>,
    ) -> futures::channel::oneshot::Receiver<bool> {
        let (tx, rx) = futures::channel::oneshot::channel();
        self.pr_work.save_gen += 1;
        let target_gen = self.pr_work.save_gen;
        self.pr_work.save_waiters.push((target_gen, tx));
        self.pump_pr_watch_save(cx);
        rx
    }

    fn pump_pr_watch_save(&mut self, cx: &mut Context<Self>) {
        // Not over the file before it has been read.
        if self.pr_work.saving || !self.pr_work.loaded {
            self.pr_work.save_again = true;
            return;
        }
        self.pr_work.saving = true;
        let writing_gen = self.pr_work.save_gen;
        let store = self.pr_watch.clone();
        cx.spawn(async move |this, cx| {
            let saved = cx.background_executor().spawn(async move { store.save() }).await;
            let ok = match saved {
                Ok(()) => true,
                Err(error) => {
                    eprintln!("[tempest] could not save pr-watch.json: {error}");
                    false
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.pr_work.saving = false;
                let waiters = std::mem::take(&mut this.pr_work.save_waiters);
                for (target_gen, tx) in waiters {
                    if target_gen <= writing_gen {
                        let _ = tx.send(ok);
                    } else {
                        this.pr_work.save_waiters.push((target_gen, tx));
                    }
                }
                // Something may have changed while that was being written.
                if std::mem::take(&mut this.pr_work.save_again) {
                    this.pump_pr_watch_save(cx);
                }
            });
        })
        .detach();
    }

    /// Type messages into the agent auto-fix works with. What reached it
    /// is remembered; what did not is sent again at a later poll.
    fn tell_agent(
        &mut self,
        url: &str,
        watch: &Watch,
        token: TellToken,
        tells: Vec<(String, Delivery)>,
        lock_keys: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let url = url.to_owned();
        let test_post = self.pick_post.clone();
        let resolved_worktree = watch.worktree_path.clone().or_else(|| self.pr_worktree_path(&url));
        let mut resolved_agent = watch.agent_id.clone();
        let agent_gone = resolved_agent.as_deref().is_some_and(|id| {
            test_post.is_none()
                && self.host.is_some()
                && !self.hosted.contains_key(id)
                && resolved_worktree.as_deref().is_some_and(|wt| {
                    !self.worktree_has_tab_terminal(wt, id)
                        || self.live_hosted_agent_terminal(&url, wt).is_some()
                })
        });
        if (resolved_agent.is_none() || agent_gone)
            && let Some(wt) = resolved_worktree.as_deref()
            && let Some(found) = self.pr_agent_terminal(&url, wt)
        {
            resolved_agent = Some(found.clone());
            let entry = self.pr_watch.entry(&url);
            if entry.worktree_path.is_none() {
                entry.worktree_path = Some(wt.to_owned());
            }
            entry.agent_id = Some(found);
            self.save_pr_watch(cx);
        }
        let pr_label = self.pr_display_label(&url, resolved_worktree.as_deref());
        let has_listed_worktree =
            resolved_worktree.as_deref().is_some_and(|wt| self.is_listed_worktree(wt));
        let trouble = match (&resolved_agent, &self.host, &test_post) {
            (_, None, None) => Some(format!(
                "Auto-fix for {pr_label} cannot reach agents because Tempest is running without herdr-core."
            )),
            (None, _, _) if has_listed_worktree => Some(format!(
                "Auto-fix for {pr_label} has news, but no agent is running in this worktree. Start an agent there, or turn off Auto-fix."
            )),
            (None, _, _) => Some(format!(
                "Auto-fix for {pr_label} has news, but its worktree is no longer open in Tempest."
            )),
            _ => None,
        };
        if let Some(trouble) = trouble {
            for k in &lock_keys {
                self.pr_checks_sending.remove(k);
            }
            self.pr_work.finish_tell(&url, token);
            self.fix_trouble(&url, trouble, resolved_worktree, resolved_agent, cx);
            return;
        }
        let Some(agent) = resolved_agent else {
            for k in &lock_keys {
                self.pr_checks_sending.remove(k);
            }
            self.pr_work.finish_tell(&url, token);
            return;
        };
        let host_client = self.host.as_ref().map(|h| h.client().clone());
        let paths = self.paths.clone();
        let target_worktree = resolved_worktree.clone();
        let target_agent = agent.clone();
        cx.spawn(async move |this, cx| {
            let (delivered, error) = cx
                .background_executor()
                .spawn(async move {
                    let mut delivered = Vec::new();
                    if let Some(post) = test_post {
                        for (message, delivery) in tells {
                            match post.post(&agent, &agent, &message, true) {
                                Ok(()) => delivered.push(delivery),
                                Err(error) => return (delivered, Some((String::new(), error))),
                            }
                        }
                        return (delivered, None);
                    }
                    let Some(client) = host_client else {
                        return (
                            delivered,
                            Some((
                                "no_host".to_owned(),
                                "Tempest is running without herdr-core.".to_owned(),
                            )),
                        );
                    };
                    let mut control = Control::new(client, paths, Caller::default());
                    for (message, delivery) in tells {
                        let sent = control.send(SendMessageParams {
                            target_id: agent.clone(),
                            message,
                            from_agent_id: None,
                            no_header: true,
                            raw: false,
                            now: false,
                            enter: None,
                            ..Default::default()
                        });
                        match sent {
                            Ok(_) => delivered.push(delivery),
                            Err(error) => {
                                return (delivered, Some((error.code.to_owned(), error.message)));
                            }
                        }
                    }
                    (delivered, None)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Record delivered receipts BEFORE releasing `pr_checks_sending`
                // so a concurrent manual send cannot slip in between release and
                // persistence. A delivery that already reached the agent during
                // the same Auto-fix activation still records its check receipts
                // even if the PR closed in the meantime (keeping PR Review's
                // sent badge and duplicate-send warning accurate), while
                // `handled` stays cleared on finished watches and trouble
                // notices are suppressed once the PR is closed/finished.
                let standing = this.pr_work.finish_tell(&url, token);
                let watch = this.pr_watch.get(&url);
                let same_activation = standing.same_activation && watch.auto_fix;
                if same_activation && !delivered.is_empty() {
                    let watch = this.pr_watch.entry(&url);
                    for delivery in &delivered {
                        watch.delivered(delivery);
                    }
                    if watch.finished {
                        watch.handled.clear();
                    }
                    this.save_pr_watch(cx);
                }
                for k in &lock_keys {
                    this.pr_checks_sending.remove(k);
                }
                let active = standing.still_open
                    && watch.auto_fix
                    && !watch.finished
                    && !this.pr_is_done(&url);
                if !active {
                    cx.notify();
                    return;
                }
                match error {
                    Some((code, error)) => {
                        let worktree_path = target_worktree
                            .clone()
                            .or_else(|| this.pr_watch.get(&url).worktree_path)
                            .or_else(|| this.pr_worktree_path(&url));
                        let pr_label = this.pr_display_label(&url, worktree_path.as_deref());
                        let has_listed_worktree = worktree_path
                            .as_deref()
                            .is_some_and(|wt| this.is_listed_worktree(wt));
                        let said = match code.as_str() {
                            "agent_not_found" | "agent_not_running" => {
                                if has_listed_worktree {
                                    format!(
                                        "Auto-fix for {pr_label} could not reach its agent because that agent is no longer running."
                                    )
                                } else {
                                    format!(
                                        "Auto-fix for {pr_label} could not reach its agent because its worktree or agent is no longer running."
                                    )
                                }
                            }
                            "agent_needs_input" => format!(
                                "Auto-fix for {pr_label} is waiting because its agent is paused at a prompt."
                            ),
                            _ => format!("Auto-fix for {pr_label} could not tell the agent: {error}"),
                        };
                        this.fix_trouble(&url, said, worktree_path, Some(target_agent), cx);
                    }
                    None => {
                        this.pr_work.fix_trouble.remove(&url);
                        this.clear_pr_auto_fix_notice(&url);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Say what auto-fix could not do, once until it changes.
    fn fix_trouble(
        &mut self,
        url: &str,
        said: String,
        worktree_path: Option<String>,
        agent_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.pr_work.fix_trouble.get(url) != Some(&said) {
            self.pr_work.fix_trouble.insert(url.to_owned(), said.clone());
            self.set_notice_with_action(
                said,
                NoticeActionKind::PrAutoFix { url: url.to_owned(), worktree_path, agent_id },
                cx,
            );
        }
    }

    /// Pin a live hosted agent terminal's full identity for `Control::send`,
    /// refusing terminals outside `expected_worktree` or remote terminals whose
    /// SSH machine identity is unavailable.
    fn pin_hosted_target(
        &self,
        id: &str,
        expected_worktree: Option<&str>,
    ) -> Option<MergeNotifyTarget> {
        let hosted = self.hosted.get(id)?;
        if AgentKind::parse(&hosted.kind).is_none()
            || expected_worktree.is_some_and(|wt| hosted.worktree != wt)
        {
            return None;
        }
        let (expected_machine_target, expected_machine_id) =
            if tempest_term::hosted::is_remote(&hosted.address) {
                let machine = hosted.address.split_once('/').map(|(m, _)| m)?;
                let target = self.machine_target(machine)?.to_owned();
                let mid = self.machine_id(machine).filter(|id| !id.is_empty())?.to_owned();
                (Some(target), Some(mid))
            } else {
                (None, None)
            };
        Some(MergeNotifyTarget {
            id: id.to_owned(),
            expected_address: Some(hosted.address.clone()),
            expected_worktree: Some(hosted.worktree.clone()),
            expected_kind: Some(hosted.kind.clone()),
            expected_machine_target,
            expected_machine_id,
            expected_instance: hosted.instance.clone(),
            expected_created_ms: Some(hosted.created_ms),
        })
    }

    /// Resolve a live local PTY agent terminal in `worktree_path` when Tempest
    /// is running without `herdr-core` (`TEMPEST_NO_DAEMON=1`).
    fn local_pty_agent_terminal(
        &self,
        url: &str,
        watch: &Watch,
        worktree_path: &str,
        excluded: Option<&HashSet<String>>,
        cx: &gpui_kit::App,
    ) -> Option<(String, tempest_term::Terminal)> {
        if hosts::is_host_path(worktree_path) {
            return None;
        }
        let (tab_agents, _) = self.worktree_tab_agents(worktree_path);
        let live_local = |tid: &str| {
            if excluded.is_some_and(|set| set.contains(tid))
                || !tab_agents.iter().any(|agent_id| agent_id == tid)
            {
                return None;
            }
            let tv = self.terminals.get(&(worktree_path.to_owned(), tid.to_owned()))?;
            let view = tv.read(cx);
            view.exit_code().is_none().then(|| (tid.to_owned(), view.terminal().clone()))
        };
        if let Some(id) = watch.agent_id.as_deref()
            && let Some(found) = live_local(id)
        {
            return Some(found);
        }
        let key = pr_key(url);
        if let Some((wt, tid)) = self.pr_work.pr_origin_agent.get(&key)
            && wt == worktree_path
            && let Some(found) = live_local(tid)
        {
            return Some(found);
        }
        tab_agents.iter().find_map(|tid| live_local(tid))
    }

    /// Whether the pull request's target agent belongs to a known SSH host
    /// whose connection or machine identity (`id`) is not ready yet.
    ///
    /// While an SSH machine is disconnected, `herdr-core` omits its terminals
    /// from `self.hosted` by design; and even if a terminal is listed,
    /// [`Self::pin_hosted_target`] refuses to pin it until `machine_target`
    /// and `machine_id` are known.
    fn remote_host_not_yet_ready(&self, watch: &Watch, resolved_worktree: Option<&str>) -> bool {
        let host_machine = resolved_worktree.and_then(|wt| {
            let (machine, _) = hosts::parse_host_path(wt)?;
            let known_host = self.host_folders.find(wt).is_some()
                || self.machines.iter().any(|m| m.name == machine)
                || self.hosted.values().any(|h| h.worktree == wt);
            known_host.then_some(machine)
        });
        let agent_machine = watch
            .agent_id
            .as_deref()
            .and_then(|id| self.hosted.get(id))
            .filter(|h| {
                tempest_term::hosted::is_remote(&h.address)
                    && resolved_worktree.is_none_or(|wt| h.worktree == wt)
            })
            .and_then(|h| h.address.split_once('/').map(|(m, _)| m));
        let Some(machine) = host_machine.or(agent_machine) else {
            return false;
        };
        !self.machines.iter().any(|m| m.name == machine && m.is_connected() && !m.id.is_empty())
    }

    /// Resolve the live agent terminal to inform about an auto-merged PR, wait
    /// if hosted/SSH state is not authoritative yet, or report unavailable if
    /// no live agent is running for it.
    fn merge_notify_target(
        &self,
        url: &str,
        watch: &Watch,
        resolved_worktree: Option<&str>,
        test_post: bool,
        cx: &gpui_kit::App,
    ) -> MergeNotifyResolution {
        if !self.hosted_snapshot_ready {
            return MergeNotifyResolution::NotYetKnown;
        }
        let dead = self.pr_work.merge_notify_dead_agents.get(url);
        let is_dead = |id: &str| dead.is_some_and(|set| set.contains(id));
        if test_post {
            if self.remote_host_not_yet_ready(watch, resolved_worktree) {
                return MergeNotifyResolution::NotYetKnown;
            }
            if let Some(id) = watch.agent_id.as_deref()
                && !is_dead(id)
            {
                let agent_gone = self.host.is_some()
                    && !self.hosted.contains_key(id)
                    && resolved_worktree.is_some_and(|wt| {
                        !self.worktree_has_tab_terminal(wt, id)
                            || self.live_hosted_agent_terminal_excluding(url, wt, dead).is_some()
                    });
                if !agent_gone {
                    let pinned = self.pin_hosted_target(id, resolved_worktree);
                    return MergeNotifyResolution::Ready(Box::new(
                        MergeNotifyTransport::TestPost { id: id.to_owned(), pinned },
                    ));
                }
            }
            if let Some(wt) = resolved_worktree {
                if let Some(live) = self.live_hosted_agent_terminal_excluding(url, wt, dead) {
                    let pinned = self.pin_hosted_target(&live, Some(wt));
                    return MergeNotifyResolution::Ready(Box::new(
                        MergeNotifyTransport::TestPost { id: live, pinned },
                    ));
                }
                if let Some(id) = self.pr_agent_terminal(url, wt).filter(|id| !is_dead(id)) {
                    let pinned = self.pin_hosted_target(&id, Some(wt));
                    return MergeNotifyResolution::Ready(Box::new(
                        MergeNotifyTransport::TestPost { id, pinned },
                    ));
                }
            }
            return MergeNotifyResolution::Unavailable;
        }
        if self.host.is_none() {
            return match resolved_worktree
                .and_then(|wt| self.local_pty_agent_terminal(url, watch, wt, dead, cx))
            {
                Some((id, terminal)) => {
                    MergeNotifyResolution::Ready(Box::new(MergeNotifyTransport::LocalPty {
                        id,
                        terminal,
                    }))
                }
                None => MergeNotifyResolution::Unavailable,
            };
        }
        let pinned = watch
            .agent_id
            .as_deref()
            .filter(|id| !is_dead(id))
            .and_then(|id| self.pin_hosted_target(id, resolved_worktree))
            .or_else(|| {
                resolved_worktree
                    .and_then(|wt| self.live_hosted_agent_terminal_excluding(url, wt, dead))
                    .and_then(|id| self.pin_hosted_target(&id, resolved_worktree))
            });
        match pinned {
            Some(target) => {
                MergeNotifyResolution::Ready(Box::new(MergeNotifyTransport::Hosted(target)))
            }
            None if self.remote_host_not_yet_ready(watch, resolved_worktree) => {
                MergeNotifyResolution::NotYetKnown
            }
            None => MergeNotifyResolution::Unavailable,
        }
    }

    /// Record that auto-merge notification is done (either delivered or
    /// permanently unreachable) and advance the watch to archiving or finish.
    fn complete_merge_notification(
        &mut self,
        url: &str,
        detail: &Detail,
        agent_notified: bool,
        cx: &mut Context<Self>,
    ) {
        self.pr_work.merge_notify_failures.remove(url);
        self.pr_work.merge_notify_dead_agents.remove(url);
        let changed = {
            let entry = self.pr_watch.entry(url);
            let changed = !entry.merge_notified || entry.auto_merged_head.is_some();
            entry.mark_merge_notified();
            changed
        };
        if changed {
            self.save_pr_watch(cx);
        }
        let watch = self.pr_watch.get(url);
        if watch.is_active() && watch.auto_archive {
            // When a live agent was just told, leave the watch active so the
            // next poll runs auto-archive after the agent has had a chance to
            // react (and mark itself busy if it starts post-merge work). When
            // no agent was notified, archive right away.
            if !agent_notified && self.pr_work.archiving.insert(url.to_owned()) {
                self.auto_archive(url, &watch, detail, true, cx);
            }
        } else if watch.is_active() {
            self.finish_pr(url, cx);
        }
    }

    /// Handle a failed auto-merge notification attempt: mark dead targets,
    /// check for another live agent in the worktree, and advance the watch on
    /// permanent failure or exhausted retries while leaving pending state
    /// intact for retryable errors.
    #[allow(clippy::too_many_arguments)]
    fn handle_merge_notify_error(
        &mut self,
        url: &str,
        detail: &Detail,
        target_worktree: Option<&str>,
        target_agent: &str,
        is_local_pty: bool,
        code: &str,
        cx: &mut Context<Self>,
    ) {
        let watch = self.pr_watch.get(url);
        if !watch.is_active()
            || watch.dismissed
            || !watch.merge_when_ready
            || watch.merge_notified
            || watch.auto_merged_head.is_none()
        {
            self.pr_work.merge_notify_failures.remove(url);
            self.pr_work.merge_notify_dead_agents.remove(url);
            return;
        }
        if !self.hosted_snapshot_ready
            || (!is_local_pty && self.remote_host_not_yet_ready(&watch, target_worktree))
        {
            return;
        }
        let waiting_for_input = code == "agent_needs_input";
        let dead_target = matches!(
            code,
            "agent_not_found" | "agent_not_running" | "not_an_agent" | "target_changed"
        );
        if dead_target {
            self.pr_work
                .merge_notify_dead_agents
                .entry(url.to_owned())
                .or_default()
                .insert(target_agent.to_owned());
        }
        let excluded = self.pr_work.merge_notify_dead_agents.get(url);
        let fallback_live = dead_target
            && target_worktree.is_some_and(|wt| {
                if is_local_pty {
                    self.local_pty_agent_terminal(url, &watch, wt, excluded, cx).is_some()
                } else {
                    self.live_hosted_agent_terminal_excluding(url, wt, excluded).is_some()
                }
            });
        if fallback_live {
            let entry = self.pr_watch.entry(url);
            if entry.agent_id.as_deref() == Some(target_agent) {
                entry.agent_id = None;
                self.save_pr_watch(cx);
            }
        }
        let permanent =
            !fallback_live && (dead_target || matches!(code, "no_host" | "host_control_disabled"));
        let give_up = if waiting_for_input {
            false
        } else if permanent {
            true
        } else {
            let tries = self.pr_work.merge_notify_failures.entry(url.to_owned()).or_insert(0);
            *tries += 1;
            *tries >= MERGE_NOTIFY_TRIES
        };
        if give_up {
            self.complete_merge_notification(url, detail, false, cx);
        }
    }

    /// Inform the session's agent that Tempest's Merge when ready merged the
    /// pull request. Keeps `auto_merged_head` pending until delivery succeeds
    /// (so a crash before sending never loses the notification) and checks the
    /// target's scoped inbox before calling `Control::send` (so a crash after
    /// delivery and before saving `pr-watch.json` never sends a duplicate).
    /// Failures never raise a red Auto-fix trouble notice; if no live agent is
    /// reachable (or retries are exhausted) the watch advances cleanly to
    /// auto-archive or finish.
    fn notify_agent_merged(
        &mut self,
        url: &str,
        watch: &Watch,
        detail: &Detail,
        message: String,
        cx: &mut Context<Self>,
    ) {
        let url = url.to_owned();
        if self.pr_work.notifying_merged.contains(&url) {
            return;
        }
        let resolved_worktree = if watch.worktree_path.is_some() {
            watch.worktree_path.clone()
        } else if watch.let_go {
            None
        } else {
            self.pr_worktree_path_for_detail(&url, Some(detail))
        };
        if let Some(wt) = resolved_worktree.as_deref() {
            match self.pr_standing(wt, &url, detail) {
                PrStanding::Its => {}
                PrStanding::NotYetKnown => {
                    self.resolve_renamed_fork_candidates_for(wt, detail, cx);
                    return;
                }
                PrStanding::Anothers => {
                    self.complete_merge_notification(&url, detail, false, cx);
                    return;
                }
            }
        }
        let test_post = self.pick_post.clone();
        let target = match self.merge_notify_target(
            &url,
            watch,
            resolved_worktree.as_deref(),
            test_post.is_some(),
            cx,
        ) {
            MergeNotifyResolution::Ready(target) => *target,
            MergeNotifyResolution::NotYetKnown => return,
            MergeNotifyResolution::Unavailable => {
                self.complete_merge_notification(&url, detail, false, cx);
                return;
            }
        };
        let target_agent = target.id().to_owned();
        let is_local_pty = matches!(target, MergeNotifyTransport::LocalPty { .. });
        let mut updated = false;
        {
            let entry = self.pr_watch.entry(&url);
            if entry.worktree_path.is_none()
                && let Some(wt) = resolved_worktree.as_ref()
            {
                entry.worktree_path = Some(wt.clone());
                updated = true;
            }
            if entry.agent_id.as_deref() != Some(target_agent.as_str()) {
                entry.agent_id = Some(target_agent.clone());
                updated = true;
            }
        }
        if updated {
            self.save_pr_watch(cx);
        }
        self.pr_work.notifying_merged.insert(url.clone());
        let host_client = self.host.as_ref().map(|h| h.client().clone());
        let paths = self.paths.clone();
        let detail = detail.clone();
        let target_worktree = resolved_worktree;
        cx.spawn(async move |this, cx| {
            let error = cx
                .background_executor()
                .spawn(async move {
                    match target {
                        MergeNotifyTransport::TestPost { id, pinned } => {
                            if let Some(target) = pinned.as_ref()
                                && auto_merge_already_in_inbox(&paths, target, &message)
                            {
                                return None;
                            }
                            let Some(post) = test_post else {
                                return Some((
                                    "no_host".to_owned(),
                                    "Test agent post transport was cleared.".to_owned(),
                                ));
                            };
                            match post.post(&id, &id, &message, true) {
                                Ok(()) => None,
                                Err(error) => Some((error.clone(), error)),
                            }
                        }
                        MergeNotifyTransport::LocalPty { terminal, .. } => {
                            if terminal.agent_status().as_deref() == Some("blocked") {
                                return Some((
                                    "agent_needs_input".to_owned(),
                                    "Local agent is waiting at a prompt.".to_owned(),
                                ));
                            }
                            let cleaned = tempest_control::text::sanitize_message(&message);
                            if let Err(err) = terminal
                                .try_paste(&cleaned)
                                .and_then(|()| terminal.try_write(b"\r"))
                            {
                                return Some(("agent_not_running".to_owned(), err.to_string()));
                            }
                            None
                        }
                        MergeNotifyTransport::Hosted(target) => {
                            if auto_merge_already_in_inbox(&paths, &target, &message) {
                                return None;
                            }
                            let Some(client) = host_client else {
                                return Some((
                                    "no_host".to_owned(),
                                    "Tempest is running without herdr-core.".to_owned(),
                                ));
                            };
                            let mut control = Control::new(client, paths, Caller::default());
                            match control.send(SendMessageParams {
                                target_id: target.id,
                                message,
                                from_agent_id: None,
                                no_header: true,
                                raw: false,
                                now: false,
                                enter: None,
                                expected_address: target.expected_address,
                                expected_worktree: target.expected_worktree,
                                expected_kind: target.expected_kind,
                                expected_machine_target: target.expected_machine_target,
                                expected_machine_id: target.expected_machine_id,
                                expected_instance: target.expected_instance,
                                expected_created_ms: target.expected_created_ms,
                            }) {
                                Ok(_) => None,
                                Err(error) => Some((error.code.to_owned(), error.message)),
                            }
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pr_work.notifying_merged.remove(&url);
                match error {
                    None => {
                        this.complete_merge_notification(&url, &detail, true, cx);
                    }
                    Some((code, _error)) => {
                        this.handle_merge_notify_error(
                            &url,
                            &detail,
                            target_worktree.as_deref(),
                            &target_agent,
                            is_local_pty,
                            &code,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn merge_when_ready(
        &mut self,
        url: &str,
        detail: &Detail,
        head_oid: String,
        cx: &mut Context<Self>,
    ) {
        let tools = self.pr_tools();
        let (owner, repo, number) = (detail.owner.clone(), detail.repo.clone(), detail.number);
        let url = url.to_owned();
        self.notice.set(format!("Merging #{number}: its checks pass…"));
        let merging_notice_id = self.notice.current().map(|(_, id)| id);
        cx.spawn(async move |this, cx| {
            let (tools, method) = {
                let (owner, repo) = (owner.clone(), repo.clone());
                cx.background_executor()
                    .spawn(async move {
                        let method = watch::merge_method(&tools, &owner, &repo);
                        (tools, method)
                    })
                    .await
            };
            // It may have been turned off, or the pull request let go of, while
            // GitHub was asked.
            let is_wanted = this.update(cx, |this, cx| {
                let watch = this.pr_watch.get(&url);
                let is_wanted = watch.merge_when_ready && !watch.finished && !watch.dismissed;
                if is_wanted {
                    this.pr_work.merging.insert(url.clone());
                } else if !watch.merge_when_ready {
                    this.notice
                        .set(format!("Did not merge #{number}: Merge when ready was turned off."));
                    cx.notify();
                } else if let Some(id) = merging_notice_id
                    && this.notice.clear_id(id)
                {
                    cx.notify();
                }
                is_wanted
            });
            if !matches!(is_wanted, Ok(true)) {
                return;
            }
            let merged = {
                let (owner, repo, head_oid) = (owner.clone(), repo.clone(), head_oid.clone());
                cx.background_executor()
                    .spawn(async move {
                        review::merge(&tools, &owner, &repo, number, method, &head_oid)
                    })
                    .await
            };
            let flushed = this.update(cx, |this, cx| match merged {
                Ok(()) => {
                    this.pr_work.merge_failures.remove(&url);
                    this.notice.set(format!("Merged #{number}."));
                    let record_auto_merge =
                        this.pr_watch.prs.get(&url).is_some_and(|w| {
                            !w.dismissed && w.merge_when_ready && !w.merge_notified
                        });
                    if record_auto_merge {
                        let watch = this.pr_watch.entry(&url);
                        watch.auto_merged_head = Some(head_oid.clone());
                        watch.finished = false;
                        cx.notify();
                        // Keep `merging` held until `auto_merged_head` is
                        // flushed to `pr-watch.json` on disk (including after
                        // any in-flight save) before triggering the merge poll.
                        return Some(this.save_pr_watch_flushed(cx));
                    }
                    this.pr_work.merging.remove(&url);
                    this.on_pr_merge_requested(&owner, &repo, number, cx);
                    cx.notify();
                    None
                }
                Err(error) => {
                    this.pr_work.merging.remove(&url);
                    let is_conflict = review::is_merge_conflict_error(&error);
                    let failures = this.pr_work.merge_failures.entry(url.clone()).or_default();
                    if failures.0 != head_oid {
                        *failures = (head_oid.clone(), 0);
                    }
                    failures.1 += 1;
                    let again = failures.1 < MERGE_TRIES;
                    if again {
                        // Tried again at a later poll (including if a base-branch
                        // update resolves a conflict without moving this PR's head).
                        let watch = this.pr_watch.entry(&url);
                        if watch.merge_tried.as_deref() == Some(head_oid.as_str()) {
                            watch.merge_tried = None;
                        }
                        this.save_pr_watch(cx);
                    }
                    this.notice.set(if is_conflict {
                        format!("Could not merge #{number}: it has merge conflicts.")
                    } else if again {
                        format!("Could not merge #{number} (it will try again): {error}")
                    } else {
                        format!("Could not merge #{number}, and gave up on this commit: {error}")
                    });
                    if is_conflict {
                        this.on_pr_merge_conflict(&owner, &repo, number, cx);
                        return None;
                    }
                    // Seen merged, or as it is now, at once.
                    this.poll_pr(url.clone(), cx);
                    cx.notify();
                    None
                }
            });
            if let Ok(Some(flushed)) = flushed {
                let _ = flushed.await;
                let _ = this.update(cx, |this, cx| {
                    this.pr_work.merging.remove(&url);
                    this.on_pr_merge_requested(&owner, &repo, number, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Nothing more is to be done for a pull request.
    fn finish_pr(&mut self, url: &str, cx: &mut Context<Self>) {
        self.pr_watch.entry(url).finish();
        self.pr_work.bump_close_generation(url);
        self.pr_work.archive_put_off.remove(url);
        self.pr_work.fix_trouble.remove(url);
        self.pr_work.merge_notify_failures.remove(url);
        self.pr_work.merge_notify_dead_agents.remove(url);
        self.clear_pr_auto_fix_notice(url);
        self.save_pr_watch(cx);
    }

    /// Archive the worktree a merged or closed pull request came from,
    /// unless that would lose work or stop an agent in the middle of a
    /// turn. What may pass (a busy agent, unsaved work) is tried again at
    /// later polls; what cannot ends the watch. So does having archived it,
    /// but not having begun to: work can still turn up then.
    fn auto_archive(
        &mut self,
        url: &str,
        watch: &Watch,
        detail: &Detail,
        delete_branch: bool,
        cx: &mut Context<Self>,
    ) {
        let url = url.to_owned();
        let number = detail.number;
        let worktree = watch.worktree_path.as_ref().and_then(|path| {
            self.worktrees.values().flatten().find(|worktree| &worktree.path == path).cloned()
        });
        let (Some(worktree), Some(manager)) = (worktree, self.manager.clone()) else {
            self.pr_work.archiving.remove(&url);
            return self.finish_pr(&url, cx);
        };
        let path = worktree.path.clone();
        if worktree.path == worktree.repo_path {
            let why = "it is the repository's own folder";
            return self.never_archive(&url, number, &worktree.name, why, cx);
        }
        // Any one agent at work is enough to wait (both hosted via herdr-core
        // and local PTY agents reporting OSC 7501 status).
        let local_busy = self.host.is_none() && {
            let (tab_agents, _) = self.worktree_tab_agents(&path);
            tab_agents.iter().any(|tid| {
                self.terminals.get(&(path.clone(), tid.clone())).is_some_and(|tv| {
                    let view = tv.read(cx);
                    view.exit_code().is_none()
                        && matches!(
                            view.terminal().agent_status().as_deref(),
                            Some("working" | "blocked")
                        )
                })
            })
        };
        let busy = local_busy
            || self.hosted.values().filter(|hosted| hosted.worktree == path).any(|hosted| {
                matches!(hosted.activity(), Some(Activity::Working | Activity::NeedsInput))
            });
        if busy {
            return self.put_off_archive(
                &url,
                number,
                &worktree.name,
                "an agent in it is busy",
                cx,
            );
        }
        let tools = self.pr_tools();
        let vcs = self.worktree_vcs(&path);
        let head_oid = detail.head_ref_oid.clone();
        let head_branch = detail.head_ref_name.clone();
        cx.spawn(async move |this, cx| {
            let (blocker, work, current, deletable) = {
                let folder = PathBuf::from(&path);
                let expected = head_branch.clone();
                cx.background_executor()
                    .spawn(async move {
                        let blocker: WouldLose = Box::new(move |folder| {
                            watch::archive_blocker(&tools, folder, vcs, &expected, &head_oid)
                        });
                        // All that can stop it after the archive script, or what
                        // did so would not be seen here before the next attempt.
                        let target = manager.lock().sidebar_target(&path);
                        let found = match target {
                            Some(target) => {
                                target.work_to_lose(&blocker).unwrap_or(Some(watch::UNSURE))
                            }
                            None => blocker(&folder),
                        };
                        let manager = manager.lock();
                        let current = manager.worktree_vcs_info(&path).map(|(_, branch)| branch);
                        // Looked at again after the archive script.
                        let work = UnsavedWork::KeepIf(blocker);
                        (found, work, current, manager.deletable_branch(&path))
                    })
                    .await
            };
            let _ = this.update(cx, |this, cx| {
                // Only the worktree whose branch the pull request is.
                let Some(current) = current else {
                    let why = "its branch could not be read";
                    return this.put_off_archive(&url, number, &worktree.name, why, cx);
                };
                if current != head_branch {
                    return this.never_archive(
                        &url,
                        number,
                        &worktree.name,
                        watch::OTHER_BRANCH,
                        cx,
                    );
                }
                if let Some(why) = blocker {
                    if why == watch::OTHER_BRANCH {
                        return this.never_archive(&url, number, &worktree.name, why, cx);
                    }
                    return this.put_off_archive(&url, number, &worktree.name, why, cx);
                }
                // Its tabs are ended, and what is only in an editor with them.
                if this.has_unsaved_editors_in_worktree(&worktree.path, cx) {
                    let why = "a file in it has unsaved changes in the editor";
                    return this.put_off_archive(&url, number, &worktree.name, why, cx);
                }
                // The pull request's branch, and no other.
                let branch = deletable.filter(|branch| delete_branch && branch.name == head_branch);
                let put_off = this.pr_work.archive_put_off.get(&url).cloned().unwrap_or_default();
                let name = worktree.name.clone();
                this.notice.set(format!("#{number} is done: archiving {name}."));
                let end = this.try_archive_worktree(worktree, branch, work, put_off.script, cx);
                cx.spawn(async move |this, cx| {
                    let ended = end.await.ok();
                    let _ = this.update(cx, |this, cx| {
                        this.auto_archive_ended(&url, number, &name, put_off.stopped, ended, cx);
                    });
                })
                .detach();
            });
        })
        .detach();
    }

    /// Archiving the worktree of a pull request has ended, or was not begun.
    /// If work turned up that would be lost, it is tried again once that is
    /// dealt with, without running its script again if it had run: that would
    /// write the same files. A second time ends the watch, or its tabs could be
    /// ended and brought back at every poll.
    fn auto_archive_ended(
        &mut self,
        url: &str,
        number: u64,
        name: &str,
        stopped_before: bool,
        ended: Option<Result<(), NotArchived>>,
        cx: &mut Context<Self>,
    ) {
        self.pr_work.archiving.remove(url);
        match ended {
            Some(Err(kept @ NotArchived::WouldLoseWork { why: watch::OTHER_BRANCH, .. })) => {
                let hint = kept.script_hint();
                let notice = format!(
                    "#{number} is done; {name} was not archived: {}.{hint}",
                    watch::OTHER_BRANCH
                );
                self.show_notice(notice, cx);
                self.finish_pr(url, cx);
            }
            Some(Err(kept @ NotArchived::WouldLoseWork { why, script_ran }))
                if !stopped_before && self.pr_watch.get(url).auto_archive =>
            {
                let script = if script_ran { ArchiveScript::Skip } else { ArchiveScript::Run };
                let put_off = PutOff { why: why.to_owned(), stopped: true, script };
                self.pr_work.archive_put_off.insert(url.to_owned(), put_off);
                let hint = kept.script_hint();
                let notice =
                    format!("#{number} is done; {name} will be archived later: {why}.{hint}");
                self.show_notice(notice, cx);
            }
            _ => self.finish_pr(url, cx),
        }
    }

    /// Not archived, for a reason that will not pass: the watch ends.
    fn never_archive(
        &mut self,
        url: &str,
        number: u64,
        name: &str,
        why: &str,
        cx: &mut Context<Self>,
    ) {
        self.pr_work.archiving.remove(url);
        self.notice.set(format!("#{number} is done; {name} was not archived: {why}."));
        self.finish_pr(url, cx);
    }

    /// Not archived yet, for a reason that may pass: said once.
    fn put_off_archive(
        &mut self,
        url: &str,
        number: u64,
        name: &str,
        why: &str,
        cx: &mut Context<Self>,
    ) {
        self.pr_work.archiving.remove(url);
        let put_off = self.pr_work.archive_put_off.entry(url.to_owned()).or_default();
        if put_off.why != why {
            put_off.why = why.to_owned();
            self.notice.set(format!("#{number} is done; {name} will be archived later: {why}."));
            cx.notify();
        }
    }

    /// Whether a pull request is known to be merged or closed.
    /// Trusts a freshly fetched GitHub state when available so a reopened PR
    /// is never stuck behind an older `watch.finished` flag.
    pub(super) fn pr_is_done(&self, url: &str) -> bool {
        let key = pr_key(url);
        if let Some(detail) = self.pr_statuses.get(&key).and_then(|(_, detail)| detail.as_ref()) {
            return matches!(detail.state, DetailState::Merged | DetailState::Closed);
        }
        self.pr_watch.prs.get(&key).is_some_and(|watch| watch.finished)
    }
}

impl AppView {
    // --- What the panel's menus do ---

    pub(super) fn set_pr_watch_option(
        &mut self,
        url: &str,
        option: WatchOption,
        on: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = pr_key(url);
        // Who auto-fix tells, and which worktree is archived: the panel's,
        // falling back to the worktree's known agent if the panel has none yet.
        let panel_agent = self.session_panel_agent_terminal(cx);
        let worktree = self.selected.clone();
        self.core.update(cx, |core, cx| {
            let agent = panel_agent
                .or_else(|| worktree.as_deref().and_then(|wt| core.pr_agent_terminal(&url, wt)));
            let op = PreloadWatchOp::SetOption {
                option,
                on,
                agent,
                worktree,
                now_iso: iso8601(now_ms()),
            };
            if option == WatchOption::AutoFix {
                core.pr_work.bump_fix_generation(&url);
                core.pr_work.auto_assigned_agent.remove(&url);
                core.pr_work.fix_trouble.remove(&url);
                core.clear_pr_auto_fix_notice(&url);
            }
            if option == WatchOption::MergeWhenReady && !on {
                core.pr_work.merge_failures.remove(&url);
                core.pr_work.merge_notify_failures.remove(&url);
                core.pr_work.merge_notify_dead_agents.remove(&url);
            }
            if on {
                core.pr_work.archive_put_off.remove(&url);
                core.pr_work.merge_failures.remove(&url);
                core.pr_work.merge_notify_failures.remove(&url);
                core.pr_work.merge_notify_dead_agents.remove(&url);
                core.pr_work.unknown_mergeable_polls.remove(&url);
            }
            if !core.pr_work.loaded {
                core.pr_work
                    .pending_ops
                    .push(PendingWatchOp::Pr { url: url.clone(), op: op.clone() });
            }
            apply_preload_watch_op(core.pr_watch.entry(&url), &op);
            core.save_pr_watch(cx);
            if on {
                if core.pr_work.loaded {
                    core.poll_pr(url, cx);
                } else {
                    core.pr_work.poll_after_load.insert(url);
                }
            }
            cx.notify();
        });
    }

    pub(super) fn dismiss_pr(&mut self, url: &str, cx: &mut Context<Self>) {
        let url = pr_key(url);
        self.core.update(cx, |core, cx| {
            core.pr_work.bump_fix_generation(&url);
            core.pr_work.auto_assigned_agent.remove(&url);
            core.pr_work.fix_trouble.remove(&url);
            core.pr_work.merge_notify_failures.remove(&url);
            core.pr_work.merge_notify_dead_agents.remove(&url);
            core.clear_pr_auto_fix_notice(&url);
            let op = PreloadWatchOp::Dismiss;
            if !core.pr_work.loaded {
                core.pr_work
                    .pending_ops
                    .push(PendingWatchOp::Pr { url: url.clone(), op: op.clone() });
            }
            apply_preload_watch_op(core.pr_watch.entry(&url), &op);
            core.save_pr_watch(cx);
            cx.notify();
        });
    }

    /// Convert to draft, or mark ready for review.
    pub(super) fn set_pr_draft(
        &mut self,
        url: &str,
        draft: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((owner, repo, number)) = review::parse_pr_reference(url) else {
            return;
        };
        let tools = self.core.read(cx).pr_tools();
        let url = url.to_owned();
        let core = self.core.clone();
        cx.spawn(async move |_this, cx| {
            let done = cx
                .background_executor()
                .spawn(async move {
                    if draft {
                        review::mark_draft(&tools, &owner, &repo, number)
                    } else {
                        review::mark_ready(&tools, &owner, &repo, number)
                    }
                })
                .await;
            core.update(cx, |core, cx| {
                core.notice.set(match done {
                    Ok(()) if draft => format!("#{number} is a draft."),
                    Ok(()) => format!("#{number} is ready for review."),
                    Err(error) => error,
                });
                core.poll_pr(url, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Show a pull request's changes in PR Review.
    pub(super) fn view_pr_changes(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pr) = review::parse_pr_reference(url) else {
            return;
        };
        self.close_settings(cx);
        self.pending_review = Some(pr);
        self.set_pr_review_open(true, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::PrWork;
    use crate::app_view::test_support::{
        add_second_worktree, app_on_repo, edit_unsaved, eventually, git, set_archive_script,
    };
    use gpui_kit::TestAppContext;
    use tempest_core::config::PrDefaultsConfig;
    use tempest_core::pr::review;
    use tempest_core::pr::review::{Mergeable, PushTarget};

    fn pr(number: u64, author: &str, created_at: &str) -> review::Detail {
        let json = serde_json::json!({
            "number": number, "state": "OPEN", "author": { "login": author },
            "createdAt": created_at, "url": format!("https://github.com/o/r/pull/{number}"),
        });
        review::parse_detail(&json.to_string(), "o", "r").unwrap()
    }

    /// The commit a worktree is on.
    fn head(folder: &str) -> String {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(folder)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A merged pull request of the branch and worktree `name`, which is to be
    /// archived for it.
    fn merged(
        number: u64,
        name: &str,
        folder: &str,
        core: &gpui_kit::Entity<super::AppCore>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> review::Detail {
        let mut detail = pr(number, "me", "2026-12-04T10:05:00Z");
        detail.state = review::DetailState::Merged;
        detail.head_ref_name = name.to_owned();
        detail.head_ref_oid = head(folder);
        core.update(cx, |core, _| {
            let watch = core.pr_watch.entry(&detail.url);
            watch.auto_archive = true;
            watch.worktree_path = Some(folder.to_owned());
        });
        detail
    }

    /// One poll that finds the pull request as it is, and what comes of it.
    fn poll(
        detail: &review::Detail,
        core: &gpui_kit::Entity<super::AppCore>,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        core.update(cx, |core, cx| core.act_on_pr(&detail.url, detail, None, cx));
        eventually(cx, "the poll has been acted on", |cx| {
            core.read_with(cx, |core, _| core.pr_work.archiving.is_empty())
        });
    }

    #[gpui_kit::test]
    fn auto_archive_keeps_what_turns_up_after_it_looked(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        let commit = "git -c user.name=T -c user.email=t@e.test commit -q --no-gpg-sign";
        let scripts = [
            ("clean", "true".to_owned(), None),
            ("wrote", "echo hello > handoff.txt".to_owned(), Some("may have written them")),
            // Deleting the branch would lose it.
            (
                "committed",
                format!("{commit} --allow-empty -m late"),
                Some("commits that are not in the pull request"),
            ),
        ];
        for (number, (branch, script, told)) in (1..).zip(scripts) {
            let folder = add_second_worktree(&scratch, branch, &view, cx);
            set_archive_script(&scratch, &script, &view, cx);
            let detail = merged(number, branch, &folder, &core, cx);
            poll(&detail, &core, cx);
            let (finished, notice) = core.read_with(cx, |core, _| {
                let notice = core.notice.clone_text().unwrap_or_default();
                (core.pr_watch.get(&detail.url).finished, notice)
            });
            let Some(told) = told else {
                assert!(finished && !std::path::Path::new(&folder).exists());
                continue;
            };
            assert!(notice.contains(&format!("{branch} will be archived later")), "{notice}");
            assert!(notice.contains(told), "{notice}");
            assert!(!finished && std::path::Path::new(&folder).join("notes.txt").exists());
            let branch_ref = format!("refs/heads/{branch}");
            git(&scratch.repo, &["rev-parse", "--verify", "--quiet", &branch_ref]);
        }
    }

    #[gpui_kit::test]
    fn auto_archive_keeps_a_worktree_switched_to_another_branch(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let cases = [
            // Merged PR whose archive script switches to another branch at a commit in the PR.
            (
                "feature",
                review::DetailState::Merged,
                "git checkout -q -b maintenance",
                Some("maintenance"),
            ),
            // Closed PR (no branch deletion expected) whose archive script switches branches.
            (
                "closed-pr",
                review::DetailState::Closed,
                "git checkout -q -b closed-other",
                Some("closed-other"),
            ),
            // Merged PR whose archive script detaches HEAD at a commit in the PR.
            ("detached-pr", review::DetailState::Merged, "git checkout -q --detach HEAD", None),
        ];
        for (number, (branch, state, script, other_branch)) in (1..).zip(cases) {
            let folder = add_second_worktree(&scratch, branch, &view, cx);
            set_archive_script(&scratch, script, &view, cx);
            let mut detail = merged(number, branch, &folder, &core, cx);
            detail.state = state;
            poll(&detail, &core, cx);
            let (finished, notice) = core.read_with(cx, |core, _| {
                let notice = core.notice.clone_text().unwrap_or_default();
                (core.pr_watch.get(&detail.url).finished, notice)
            });
            assert!(finished, "watch should finish after branch switch: {notice}");
            assert!(
                notice.contains(&format!(
                    "{branch} was not archived: it is no longer on the pull request's branch."
                )),
                "{notice}"
            );
            assert!(notice.contains("Its archive script may be the reason."), "{notice}");
            assert!(std::path::Path::new(&folder).join("notes.txt").exists());
            git(
                &scratch.repo,
                &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")],
            );
            if let Some(other) = other_branch {
                git(
                    &scratch.repo,
                    &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{other}")],
                );
            }
            // Subsequent polls do nothing.
            poll(&detail, &core, cx);
            assert!(std::path::Path::new(&folder).join("notes.txt").exists());
        }

        // Switching before the poll keeps the worktree without running the script.
        let marker = scratch.config.join("should-not-run");
        let folder = add_second_worktree(&scratch, "already", &view, cx);
        git(std::path::Path::new(&folder), &["checkout", "-q", "-b", "already-other"]);
        set_archive_script(&scratch, &format!("touch '{}'", marker.display()), &view, cx);
        let detail = merged(10, "already", &folder, &core, cx);
        poll(&detail, &core, cx);
        let (finished, notice) = core.read_with(cx, |core, _| {
            let notice = core.notice.clone_text().unwrap_or_default();
            (core.pr_watch.get(&detail.url).finished, notice)
        });
        assert!(finished);
        assert!(
            notice.contains(
                "already was not archived: it is no longer on the pull request's branch."
            ),
            "{notice}"
        );
        assert!(!notice.contains("archive script"), "{notice}");
        assert!(!marker.exists());
        assert!(std::path::Path::new(&folder).join("notes.txt").exists());
    }

    #[gpui_kit::test]
    fn auto_archive_waits_for_unsaved_edits_in_an_editor(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        let folder = add_second_worktree(&scratch, "typed", &view, cx);
        let detail = merged(1, "typed", &folder, &core, cx);
        let editor = edit_unsaved(&view, &folder, cx);
        poll(&detail, &core, cx);
        core.read_with(cx, |core, _| {
            let notice = core.notice.clone_text().unwrap_or_default();
            assert!(notice.contains("unsaved changes in the editor"), "{notice}");
            assert!(!core.pr_watch.get(&detail.url).finished);
        });
        assert!(editor.read_with(cx, |editor, _| editor.is_dirty()));

        // Closed without saving, there is nothing to wait for.
        core.update(cx, |core, cx| {
            core.editors.clear();
            cx.notify();
        });
        poll(&detail, &core, cx);
        assert!(!std::path::Path::new(&folder).exists());
    }

    #[gpui_kit::test]
    fn auto_archive_that_was_stopped_goes_on_once_nothing_is_in_the_way(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        let runs = scratch.config.join("script-runs");
        let script = format!("echo hello > handoff.txt; echo ran >> '{}'", runs.display());
        set_archive_script(&scratch, &script, &view, cx);
        let runs = || std::fs::read_to_string(&runs).unwrap().lines().count();
        let finished = |detail: &review::Detail, cx: &mut gpui_kit::VisualTestContext| {
            core.read_with(cx, |core, _| core.pr_watch.get(&detail.url).finished)
        };

        let folder = add_second_worktree(&scratch, "wrote", &view, cx);
        let file = std::path::Path::new(&folder).join("handoff.txt");
        let detail = merged(1, "wrote", &folder, &core, cx);
        poll(&detail, &core, cx);
        assert!(file.exists() && !finished(&detail, cx));
        // As long as the file is there nothing is begun, and nothing said again.
        core.update(cx, |core, _| core.notice.set("something else".to_owned()));
        poll(&detail, &core, cx);
        core.read_with(cx, |core, _| {
            assert_eq!(core.notice.clone_text().as_deref(), Some("something else"));
        });
        assert!(file.exists() && !finished(&detail, cx) && runs() == 1);
        // Run again, the script would write it again.
        std::fs::remove_file(&file).unwrap();
        poll(&detail, &core, cx);
        assert!(!std::path::Path::new(&folder).exists());
        assert!(finished(&detail, cx) && runs() == 1);

        // Stopped a second time, it is left to the user.
        let folder = add_second_worktree(&scratch, "again", &view, cx);
        let file = std::path::Path::new(&folder).join("handoff.txt");
        let detail = merged(2, "again", &folder, &core, cx);
        poll(&detail, &core, cx);
        assert!(!finished(&detail, cx) && runs() == 2);
        core.update(cx, |core, cx| {
            let why = tempest_core::types::UNCOMMITTED_CHANGES;
            let ended = Some(Err(super::NotArchived::WouldLoseWork { why, script_ran: true }));
            core.auto_archive_ended(&detail.url, 2, "again", true, ended, cx);
        });
        assert!(finished(&detail, cx) && file.exists());
        poll(&detail, &core, cx);
        assert!(file.exists() && runs() == 2);

        // There was no script yet when it was stopped, so the one there is now
        // has not run, and does.
        let folder = add_second_worktree(&scratch, "later", &view, cx);
        let detail = merged(3, "later", &folder, &core, cx);
        core.update(cx, |core, cx| {
            let why = tempest_core::types::UNCOMMITTED_CHANGES;
            let ended = Some(Err(super::NotArchived::WouldLoseWork { why, script_ran: false }));
            core.auto_archive_ended(&detail.url, 3, "later", false, ended, cx);
        });
        assert!(!finished(&detail, cx));
        poll(&detail, &core, cx);
        assert_eq!(runs(), 3);
    }

    #[gpui_kit::test]
    fn a_new_pull_request_of_ones_own_is_watched_as_settings_say(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (core, worktree) =
            view.read_with(cx, |app, _| (app.core.clone(), app.selected.clone()));
        let worktree = worktree.unwrap();
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        let url = |n: u64| format!("https://github.com/o/r/pull/{n}");
        core.update(cx, |app, _| {
            let path = worktree.clone();
            app.panel_prs.insert(path.clone(), (1..=4).map(url).collect());
            app.pr_viewer = Some("me".into());
            app.config.pr_defaults = Some(PrDefaultsConfig {
                auto_fix: Some(true),
                merge_when_ready: Some(true),
                auto_archive: None,
                since: Some("2026-12-04T10:00:00.000Z".into()),
            });
            // Already chosen for in the panel: left as it is.
            app.pr_watch.entry(&url(4)).auto_archive = true;
        });
        core.update(cx, |app, cx| {
            app.apply_pr_defaults(&url(1), &pr(1, "me", "2026-12-04T10:05:00Z"), cx);
            app.apply_pr_defaults(&url(2), &pr(2, "me", "2026-12-03T10:05:00Z"), cx);
            app.apply_pr_defaults(&url(3), &pr(3, "someone", "2026-12-04T10:05:00Z"), cx);
            app.apply_pr_defaults(&url(4), &pr(4, "me", "2026-12-04T10:05:00Z"), cx);
        });
        core.read_with(cx, |app, _| {
            let new = app.pr_watch.get(&url(1));
            assert!(new.auto_fix && new.merge_when_ready && !new.auto_archive);
            assert_eq!(new.worktree_path.as_deref(), Some(worktree.as_str()));
            assert!(!app.pr_watch.prs.contains_key(&url(2)), "opened before the defaults");
            assert!(!app.pr_watch.prs.contains_key(&url(3)), "someone else's");
            let chosen = app.pr_watch.get(&url(4));
            assert!(chosen.auto_archive && !chosen.auto_fix && !chosen.merge_when_ready);
        });
    }

    #[test]
    fn slow_polls_coalesce_while_superseding_polls_invalidate_older_ones() {
        let mut work = PrWork::default();
        let url = "https://github.com/o/r/pull/12";

        // Periodic poll starts: subsequent ticks see it in flight and coalesce.
        let slow = work.start_poll(url);
        assert!(work.is_polling(url));
        // When the slow poll eventually finishes, it is accepted and clears in-flight state.
        assert!(work.finish_poll(url, slow));
        assert!(!work.is_polling(url));

        // A background poll without feedback is superseded when auto-fix is enabled.
        let earlier = work.start_poll(url);
        let superseding = work.start_poll(url);
        assert!(work.is_polling(url));
        // Earlier response arriving first is discarded and keeps the newer poll active.
        assert!(!work.finish_poll(url, earlier));
        assert!(work.is_polling(url));
        // Superseding response is accepted.
        assert!(work.finish_poll(url, superseding));
        assert!(!work.is_polling(url));

        // Out-of-order completion: superseding finishes first, earlier arrives later.
        let earlier = work.start_poll(url);
        let superseding = work.start_poll(url);
        assert!(work.finish_poll(url, superseding));
        assert!(!work.is_polling(url));
        assert!(!work.finish_poll(url, earlier));
    }

    #[test]
    fn tells_are_scoped_to_the_auto_fix_activation_that_started_them() {
        let mut work = PrWork::default();
        let url = "https://github.com/o/r/pull/12";

        // Agent A starts a tell; a duplicate send in the same activation is suppressed.
        let gen_a = work.start_tell(url).unwrap();
        assert_eq!(work.start_tell(url), None);

        // User turns auto-fix off and back on for agent B while A's send is still in flight.
        work.bump_fix_generation(url);
        work.bump_fix_generation(url);

        // Agent B can start sending right away without being blocked by A's in-flight tell.
        let gen_b = work.start_tell(url).unwrap();
        assert_ne!(gen_a, gen_b);

        // A's late completion is ignored and does not clear B's in-flight slot.
        let standing_a = work.finish_tell(url, gen_a);
        assert!(!standing_a.same_activation);
        assert!(!standing_a.still_open);
        assert_eq!(work.start_tell(url), None);

        // B's completion is accepted and releases the slot.
        let standing_b = work.finish_tell(url, gen_b);
        assert!(standing_b.same_activation);
        assert!(standing_b.still_open);

        // Closing the PR invalidates open-lifecycle standing without invalidating
        // the same Auto-fix activation so already-delivered check receipts persist.
        let gen_c = work.start_tell(url).unwrap();
        work.bump_close_generation(url);
        let standing_c = work.finish_tell(url, gen_c);
        assert!(standing_c.same_activation);
        assert!(!standing_c.still_open);
        assert!(work.start_tell(url).is_some());
    }

    struct RecordingAgentPost {
        sent: parking_lot::Mutex<Vec<(String, String)>>,
    }

    impl crate::app_view::browser::AgentPost for RecordingAgentPost {
        fn post(
            &self,
            agent_id: &str,
            _label: &str,
            message: &str,
            _submit: bool,
        ) -> Result<(), String> {
            self.sent.lock().push((agent_id.to_owned(), message.to_owned()));
            Ok(())
        }
    }

    fn write_executable(path: &std::path::Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[gpui_kit::test]
    fn background_transcript_discovery_enables_autofix_and_delivers_feedback_without_focus(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use tempest_core::agents::claude_project_dir_name;
        use tempest_core::worktree::Worktree;
        use tempest_history::insights::service::Service;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        // Create a second worktree that is NEVER selected and NEVER hydrated in
        // `core.trees`, with the Session panel closed on the selected worktree.
        let bg_dir = scratch._dir.path().join("bg-wt");
        std::fs::create_dir_all(&bg_dir).unwrap();
        let bg_worktree = bg_dir.to_string_lossy().into_owned();
        let session_id = "11111111-2222-3333-4444-555555555555";
        let pr_url = "https://github.com/o/r/pull/42";

        // Write a Claude transcript where the background agent created PR #42.
        let claude = scratch._dir.path().join("claude");
        let project_dir = claude.join("projects").join(claude_project_dir_name(&bg_worktree));
        std::fs::create_dir_all(&project_dir).unwrap();
        let transcript = serde_json::json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "t1",
                    "name": "Bash",
                    "input": {"command": "gh pr create --title 'Fix'"}
                }]
            }
        });
        let tool_result = serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "t1",
                    "content": format!("Created pull request:\n{pr_url}\n")
                }]
            }
        });
        std::fs::write(
            project_dir.join(format!("{session_id}.jsonl")),
            format!("{transcript}\n{tool_result}\n"),
        )
        .unwrap();

        let gh = scratch.config.join("fake-gh-transcript");
        write_executable(
            &gh,
            r#"#!/bin/sh
case "$*" in
  "api user --jq .login")
    printf 'me\n'
    ;;
  "pr view "*)
    cat <<'JSON'
{
  "number": 42,
  "title": "Background fix",
  "body": "",
  "state": "OPEN",
  "isDraft": false,
  "author": {"login": "me"},
  "url": "https://github.com/o/r/pull/42",
  "headRefName": "feat/bg",
  "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "baseRefName": "main",
  "isCrossRepository": false,
  "createdAt": "2026-12-04T10:05:00Z",
  "updatedAt": "2026-12-04T10:05:00Z",
  "additions": 3,
  "deletions": 1,
  "changedFiles": 1,
  "mergeable": "MERGEABLE",
  "reviewDecision": null,
  "statusCheckRollup": [
    {"__typename": "CheckRun", "name": "ci/test", "status": "COMPLETED", "conclusion": "FAILURE", "detailsUrl": "https://github.com/o/r/actions/runs/1/job/10"}
  ],
  "labels": []
}
JSON
    ;;
  "api graphql "*)
    cat <<'JSON'
{
  "data": {
    "repository": {
      "pullRequest": {
        "reviewThreads": {
          "nodes": [{
            "isResolved": false,
            "isOutdated": false,
            "path": "src/lib.rs",
            "line": 12,
            "comments": {
              "nodes": [{
                "id": "PRRC_bg1",
                "author": {"login": "reviewer", "__typename": "User"},
                "authorAssociation": "MEMBER",
                "body": "Please handle the empty case."
              }]
            }
          }]
        },
        "comments": {"nodes": []},
        "reviews": {"nodes": []}
      }
    }
  }
}
JSON
    ;;
  *)
    exit 1
    ;;
esac
"#,
        );

        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        let scratch_service = Service::new(
            claude,
            scratch._dir.path().join("codex"),
            scratch._dir.path().join("brain"),
        );

        view.update(cx, |app, cx| {
            // Session panel stays CLOSED, and `scratch.worktree` stays selected.
            app.session_panel_visible = false;
            assert_eq!(app.selected.as_deref(), Some(scratch.worktree.as_str()));
            app.core.update(cx, |core, _| {
                core.config.gh_path = Some(gh.to_string_lossy().into_owned());
                core.config.pr_defaults = Some(PrDefaultsConfig {
                    auto_fix: Some(true),
                    merge_when_ready: None,
                    auto_archive: None,
                    since: Some("2026-12-04T10:00:00.000Z".into()),
                });
                core.pick_post = Some(recorder.clone());
                core.insights_service = Arc::new(parking_lot::Mutex::new(scratch_service));
                let repo_id = core.repos[0].id.clone();
                let repo_path = core.repos[0].path.clone();
                core.worktrees.entry(repo_id).or_default().push(Worktree {
                    id: "bg-wt".into(),
                    name: "bg-wt".into(),
                    path: bg_worktree.clone(),
                    repo_path,
                    title: None,
                });
                // Live background agent in the unhydrated worktree.
                core.hosted.insert(
                    "bg-agent-1".into(),
                    crate::app_view::agents::Hosted {
                        address: "t9".into(),
                        worktree: bg_worktree.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: Some("idle".into()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 0,
                        session: Some(session_id.into()),
                        instance: None,
                        created_ms: 1000,
                        notify_on_complete: true,
                    },
                );
            });
        });

        // Trigger background transcript discovery while `bg_worktree` is unfocused.
        core.update(cx, |core, cx| core.discover_session_prs(cx));

        eventually(cx, "background transcript PR discovered, watched, and auto-fixed", |cx| {
            let sent_len = recorder.sent.lock().len();
            core.read_with(cx, |core, _| {
                core.panel_prs
                    .get(&bg_worktree)
                    .is_some_and(|urls| urls.contains(&pr_url.to_owned()))
                    && core.pr_watch.get(pr_url).auto_fix
                    && sent_len > 0
            })
        });

        let watch = core.read_with(cx, |core, _| core.pr_watch.get(pr_url));
        assert_eq!(watch.worktree_path.as_deref(), Some(bg_worktree.as_str()));
        assert_eq!(watch.agent_id.as_deref(), Some("bg-agent-1"));
        assert!(!core.read_with(cx, |core, _| core.trees.contains_key(&bg_worktree)));

        let sent = recorder.sent.lock();
        assert_eq!(
            sent.len(),
            1,
            "check failure and review feedback combined in one auto-fix tell"
        );
        assert_eq!(sent[0].0, "bg-agent-1");
        assert!(sent[0].1.contains("ci/test"), "expected failing check in message: {}", sent[0].1);
        assert!(
            sent[0].1.contains("Please handle the empty case."),
            "expected review feedback in message: {}",
            sent[0].1
        );
    }

    #[gpui_kit::test]
    fn background_branch_discovery_notices_pr_and_autofixes_unfocused_unhydrated_worktree(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use tempest_core::pane::{Pane, PaneNode, PaneTab};
        use tempest_core::types::PaneTabKind;
        use tempest_core::worktree::Worktree;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        // Give the scratch repo a GitHub origin remote and create a real git
        // worktree on branch `feature/bg-pr`.
        crate::app_view::test_support::git(
            &scratch.repo,
            &["remote", "add", "origin", "git@github.com:o/r.git"],
        );
        let bg_dir = scratch._dir.path().join("feature-bg-pr");
        crate::app_view::test_support::git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "feature/bg-pr", &bg_dir.to_string_lossy()],
        );
        let bg_worktree = bg_dir.canonicalize().unwrap().to_string_lossy().into_owned();
        let pr_url = "https://github.com/o/r/pull/77";

        let gh = scratch.config.join("fake-gh-branch");
        write_executable(
            &gh,
            r#"#!/bin/sh
case "$*" in
  "pr list --repo o/r --state open "*)
    cat <<'JSON'
[
  {"number": 77, "url": "https://github.com/o/r/pull/77", "title": "BG branch PR", "state": "OPEN", "isDraft": false, "headRefName": "feature/bg-pr", "isCrossRepository": false}
]
JSON
    ;;
  "api user --jq .login")
    printf 'me\n'
    ;;
  "pr view "*)
    cat <<'JSON'
{
  "number": 77,
  "title": "BG branch PR",
  "body": "",
  "state": "OPEN",
  "isDraft": false,
  "author": {"login": "me"},
  "url": "https://github.com/o/r/pull/77",
  "headRefName": "feature/bg-pr",
  "headRefOid": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
  "baseRefName": "main",
  "isCrossRepository": false,
  "createdAt": "2026-12-04T10:05:00Z",
  "updatedAt": "2026-12-04T10:05:00Z",
  "additions": 2,
  "deletions": 0,
  "changedFiles": 1,
  "mergeable": "CONFLICTING",
  "reviewDecision": null,
  "statusCheckRollup": [],
  "labels": []
}
JSON
    ;;
  "api graphql "*)
    printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]},"comments":{"nodes":[]},"reviews":{"nodes":[]}}}}}\n'
    ;;
  *)
    exit 1
    ;;
esac
"#,
        );

        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        view.update(cx, |app, cx| {
            app.session_panel_visible = false;
            assert_eq!(app.selected.as_deref(), Some(scratch.worktree.as_str()));
            app.core.update(cx, |core, _| {
                core.config.gh_path = Some(gh.to_string_lossy().into_owned());
                core.config.pr_defaults = Some(PrDefaultsConfig {
                    auto_fix: Some(true),
                    merge_when_ready: None,
                    auto_archive: None,
                    since: Some("2026-12-04T10:00:00.000Z".into()),
                });
                core.pick_post = Some(recorder.clone());
                let repo_id = core.repos[0].id.clone();
                let repo_path = core.repos[0].path.clone();
                core.worktrees.entry(repo_id).or_default().push(Worktree {
                    id: "feature-bg-pr".into(),
                    name: "feature-bg-pr".into(),
                    path: bg_worktree.clone(),
                    repo_path,
                    title: None,
                });
                // Persist an agent tab for `bg_worktree` without hydrating `core.trees`.
                let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                tab.terminal_id = Some("persisted-agent-77".into());
                let saved = PaneNode::Leaf(Pane::new(Some(tab))).to_state();
                core.session.as_mut().unwrap().save_pane_state(&bg_worktree, saved);
            });
        });

        core.update(cx, |core, cx| core.discover_branch_prs(cx));

        // Branch discovery remembers the PR for the sidebar and fetches its
        // status, but does NOT apply PR defaults when no session opened it.
        eventually(
            cx,
            "background branch PR discovered and polled without enabling defaults",
            |cx| {
                core.read_with(cx, |core, _| {
                    core.session
                        .as_ref()
                        .and_then(|s| s.pr_state(&bg_worktree))
                        .is_some_and(|p| p.pr_url == pr_url)
                        && core.pr_statuses.get(pr_url).and_then(|(_, d)| d.as_ref()).is_some()
                })
            },
        );

        let watch = core.read_with(cx, |core, _| core.pr_watch.get(pr_url));
        assert!(!watch.auto_fix, "branch-only PR must not receive auto_fix default");
        assert!(recorder.sent.lock().is_empty(), "branch-only PR must not send feedback");
        assert!(!core.read_with(cx, |core, _| core.trees.contains_key(&bg_worktree)));

        // Once a session in that worktree is known to have opened the PR
        // (even after branch discovery already cached its status), defaults
        // take effect immediately and auto-fix delivers feedback without focus.
        core.update(cx, |core, cx| {
            core.record_panel_prs(&bg_worktree, &[pr_url.into()], Some("persisted-agent-77"), cx);
        });

        eventually(cx, "session-opened PR immediately receives defaults and auto-fixes", |cx| {
            let sent_len = recorder.sent.lock().len();
            core.read_with(cx, |core, _| core.pr_watch.get(pr_url).auto_fix && sent_len > 0)
        });

        let watch = core.read_with(cx, |core, _| core.pr_watch.get(pr_url));
        assert_eq!(watch.worktree_path.as_deref(), Some(bg_worktree.as_str()));
        assert_eq!(watch.agent_id.as_deref(), Some("persisted-agent-77"));
        assert!(!core.read_with(cx, |core, _| core.trees.contains_key(&bg_worktree)));

        let sent = recorder.sent.lock();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "persisted-agent-77");
        assert!(sent[0].1.contains("merge conflicts"), "expected conflict message: {}", sent[0].1);
    }

    #[gpui_kit::test]
    fn background_transcript_discovery_finds_opened_prs_for_pi_antigravity_and_vibe(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use tempest_core::worktree::Worktree;
        use tempest_history::insights::service::Service;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let pi_wt = scratch._dir.path().join("pi-wt").to_string_lossy().into_owned();
        let agy_wt = scratch._dir.path().join("agy-wt").to_string_lossy().into_owned();
        let vibe_wt = scratch._dir.path().join("vibe-wt").to_string_lossy().into_owned();
        let pr_pi = "https://github.com/o/r/pull/301";
        let pr_agy = "https://github.com/o/r/pull/302";
        let pr_vibe = "https://github.com/o/r/pull/303";

        // 1. Pi transcript: mentions #311, fails on #312, opens #301.
        let pi_dir = scratch._dir.path().join("pi-sessions");
        std::fs::create_dir_all(&pi_dir).unwrap();
        let pi_file = pi_dir.join("session.jsonl");
        let pi_lines = [
            serde_json::json!({"type": "session", "cwd": pi_wt}),
            serde_json::json!({"type": "message", "message": {"role": "user", "content": "Open PR"}}),
            serde_json::json!({"type": "message", "message": {"role": "assistant", "content": [
                {"type": "text", "text": "See https://github.com/o/r/pull/311"},
                {"type": "toolCall", "id": "p1", "name": "bash", "arguments": {"command": "gh pr create --fill"}},
                {"type": "toolCall", "id": "p2", "name": "bash", "arguments": {"command": "gh pr create --fill"}}
            ]}}),
            serde_json::json!({"type": "message", "message": {
                "role": "toolResult", "toolCallId": "p1", "toolName": "bash",
                "content": [{"type": "text", "text": format!("{pr_pi}\n")}], "isError": false
            }}),
            serde_json::json!({"type": "message", "message": {
                "role": "toolResult", "toolCallId": "p2", "toolName": "bash",
                "content": [{"type": "text", "text": "exists: https://github.com/o/r/pull/312\n"}], "isError": true
            }}),
        ];
        std::fs::write(&pi_file, pi_lines.iter().map(|l| format!("{l}\n")).collect::<String>())
            .unwrap();

        // 2. Antigravity transcript: mentions #321, fails on #322, opens #302.
        let agy_id = "22222222-3333-4444-5555-666666666666";
        let brain_dir = scratch._dir.path().join("agy-brain");
        let agy_logs = brain_dir.join(agy_id).join(".system_generated/logs");
        std::fs::create_dir_all(&agy_logs).unwrap();
        let agy_lines = [
            serde_json::json!({"type": "USER_INPUT", "content": "<USER_REQUEST>Open PR</USER_REQUEST>"}),
            serde_json::json!({"type": "PLANNER_RESPONSE", "content": "See https://github.com/o/r/pull/321", "tool_calls": [
                {"name": "run_command", "args": {"CommandLine": "gh pr create --fill", "WaitMsBeforeAsync": 5000}},
                {"name": "run_command", "args": {"CommandLine": "gh pr create --fill", "WaitMsBeforeAsync": 5000}}
            ]}),
            serde_json::json!({"type": "GENERIC", "status": "DONE", "exit_code": 0, "content": format!("{pr_agy}\n")}),
            serde_json::json!({"type": "GENERIC", "status": "DONE", "exit_code": 1, "content": "exists: https://github.com/o/r/pull/322\n"}),
        ];
        std::fs::write(
            agy_logs.join("transcript_full.jsonl"),
            agy_lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
        )
        .unwrap();

        // 3. Mistral Vibe unified session: mentions #331, fails on #332, opens #303.
        let vibe_id = "33333333-4444-5555-6666-777777777777";
        let vibe_home = scratch._dir.path().join("vibe-home");
        let vibe_gen =
            vibe_home.join("logs/session/unified").join(vibe_id).join("generations/0001");
        std::fs::create_dir_all(&vibe_gen).unwrap();
        std::fs::write(
            vibe_gen.join("checkpoint.json"),
            serde_json::json!({
                "context": {
                    "messages": [
                        {"role": "user", "content": "Open PR"},
                        {
                            "role": "assistant",
                            "content": "See https://github.com/o/r/pull/331",
                            "tool_calls": [
                                {"id": "v1", "function": {"name": "bash", "arguments": "{\"command\":\"gh pr create --fill\"}"}},
                                {"id": "v2", "function": {"name": "bash", "arguments": "{\"command\":\"gh pr create --fill\"}"}}
                            ]
                        },
                        {"role": "tool", "tool_call_id": "v1", "content": format!("{pr_vibe}\n")},
                        {"role": "tool", "tool_call_id": "v2", "content": "{\"stdout\":\"\",\"stderr\":\"https://github.com/o/r/pull/332\",\"returncode\":1}"}
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();

        let gh = scratch.config.join("fake-gh-all-agents");
        write_executable(
            &gh,
            r#"#!/bin/sh
case "$*" in
  "api user --jq .login")
    printf 'me\n'
    ;;
  "pr view 301 "*|"pr view 302 "*|"pr view 303 "*)
    num=$(printf '%s\n' "$*" | awk '{print $3}')
    cat <<JSON
{"number":$num,"title":"PR $num","body":"","state":"OPEN","isDraft":false,"author":{"login":"me"},"url":"https://github.com/o/r/pull/$num","headRefName":"feat/$num","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-04T10:05:00Z","updatedAt":"2026-12-04T10:05:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"MERGEABLE","reviewDecision":null,"statusCheckRollup":[],"labels":[]}
JSON
    ;;
  "api graphql "*)
    printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]},"comments":{"nodes":[]},"reviews":{"nodes":[]}}}}}\n'
    ;;
  *)
    exit 1
    ;;
esac
"#,
        );

        let service = Service::new(
            scratch._dir.path().join("claude-empty"),
            scratch._dir.path().join("codex-empty"),
            brain_dir,
        )
        .with_vibe_dir(vibe_home);

        core.update(cx, |core, _| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            core.config.pr_defaults = Some(PrDefaultsConfig {
                auto_fix: Some(true),
                merge_when_ready: Some(true),
                auto_archive: Some(true),
                since: Some("2026-12-04T10:00:00.000Z".into()),
            });
            core.insights_service = Arc::new(parking_lot::Mutex::new(service));
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            for (id, path, tid, kind, session) in [
                ("pi-wt", &pi_wt, "agent-pi", "pi", pi_file.to_string_lossy().into_owned()),
                ("agy-wt", &agy_wt, "agent-agy", "antigravity", agy_id.to_owned()),
                ("vibe-wt", &vibe_wt, "agent-vibe", "vibe", vibe_id.to_owned()),
            ] {
                core.worktrees.entry(repo_id.clone()).or_default().push(Worktree {
                    id: id.into(),
                    name: id.into(),
                    path: path.clone(),
                    repo_path: repo_path.clone(),
                    title: None,
                });
                core.hosted.insert(
                    tid.into(),
                    crate::app_view::agents::Hosted {
                        address: tid.into(),
                        worktree: path.clone(),
                        kind: kind.into(),
                        pid: None,
                        state: Some("idle".into()),
                        labelled_at: 0,
                        turn: 1,
                        seen_turn: 0,
                        session: Some(session),
                        instance: None,
                        created_ms: 1000,
                        notify_on_complete: true,
                    },
                );
            }
        });

        core.update(cx, |core, cx| core.discover_session_prs(cx));

        eventually(cx, "Pi, Antigravity, and Vibe opened PRs discovered and watched", |cx| {
            core.read_with(cx, |core, _| {
                [pr_pi, pr_agy, pr_vibe].iter().all(|url| {
                    let w = core.pr_watch.get(url);
                    w.auto_fix && w.merge_when_ready && w.auto_archive
                })
            })
        });

        core.read_with(cx, |core, _| {
            assert_eq!(core.pr_watch.get(pr_pi).agent_id.as_deref(), Some("agent-pi"));
            assert_eq!(core.pr_watch.get(pr_pi).worktree_path.as_deref(), Some(pi_wt.as_str()));
            assert_eq!(core.pr_watch.get(pr_agy).agent_id.as_deref(), Some("agent-agy"));
            assert_eq!(core.pr_watch.get(pr_agy).worktree_path.as_deref(), Some(agy_wt.as_str()));
            assert_eq!(core.pr_watch.get(pr_vibe).agent_id.as_deref(), Some("agent-vibe"));
            assert_eq!(core.pr_watch.get(pr_vibe).worktree_path.as_deref(), Some(vibe_wt.as_str()));
            for skipped in [
                "https://github.com/o/r/pull/311",
                "https://github.com/o/r/pull/312",
                "https://github.com/o/r/pull/321",
                "https://github.com/o/r/pull/322",
                "https://github.com/o/r/pull/331",
                "https://github.com/o/r/pull/332",
            ] {
                assert!(!core.pr_watch.prs.contains_key(skipped), "{skipped} must not be watched");
            }
        });
    }

    #[gpui_kit::test]
    fn poll_prs_applies_defaults_to_known_background_pr_with_session_panel_closed(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::session_state::OpenPrState;
        use tempest_core::worktree::Worktree;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let bg_worktree = scratch._dir.path().join("other-wt").to_string_lossy().into_owned();
        let pr_url = "https://github.com/o/r/pull/88";

        let gh = scratch.config.join("fake-gh-known");
        write_executable(
            &gh,
            r#"#!/bin/sh
case "$*" in
  "api user --jq .login")
    printf 'me\n'
    ;;
  "pr view "*)
    cat <<'JSON'
{
  "number": 88,
  "title": "Known background PR",
  "body": "",
  "state": "OPEN",
  "isDraft": false,
  "author": {"login": "me"},
  "url": "https://github.com/o/r/pull/88",
  "headRefName": "feat/known",
  "headRefOid": "cccccccccccccccccccccccccccccccccccccccc",
  "baseRefName": "main",
  "isCrossRepository": false,
  "createdAt": "2026-12-04T10:05:00Z",
  "updatedAt": "2026-12-04T10:05:00Z",
  "additions": 1,
  "deletions": 0,
  "changedFiles": 1,
  "mergeable": "MERGEABLE",
  "reviewDecision": null,
  "statusCheckRollup": [],
  "labels": []
}
JSON
    ;;
  "api graphql "*)
    printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]},"comments":{"nodes":[]},"reviews":{"nodes":[]}}}}}\n'
    ;;
  *)
    exit 1
    ;;
esac
"#,
        );

        view.update(cx, |app, cx| {
            app.session_panel_visible = false;
            app.core.update(cx, |core, cx| {
                core.config.gh_path = Some(gh.to_string_lossy().into_owned());
                core.config.pr_defaults = Some(PrDefaultsConfig {
                    auto_fix: Some(true),
                    merge_when_ready: None,
                    auto_archive: None,
                    since: Some("2026-12-04T10:00:00.000Z".into()),
                });
                let repo_id = core.repos[0].id.clone();
                let repo_path = core.repos[0].path.clone();
                core.worktrees.entry(repo_id).or_default().push(Worktree {
                    id: "other-wt".into(),
                    name: "other-wt".into(),
                    path: bg_worktree.clone(),
                    repo_path,
                    title: None,
                });
                core.remember_pr(
                    &bg_worktree,
                    OpenPrState { bookmark_name: None, pr_url: pr_url.into(), linked: true },
                    cx,
                );
            });
        });

        core.update(cx, |core, cx| core.poll_prs(cx));

        eventually(cx, "known background PR polled and defaults applied", |cx| {
            core.read_with(cx, |core, _| {
                core.pr_watch.get(pr_url).auto_fix
                    && core.pr_watch.get(pr_url).worktree_path.as_deref()
                        == Some(bg_worktree.as_str())
            })
        });
    }

    #[gpui_kit::test]
    fn tell_agent_resolves_missing_agent_id_from_background_hosted_agent(cx: &mut TestAppContext) {
        use std::sync::Arc;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let bg_worktree = scratch._dir.path().join("hosted-only-wt").to_string_lossy().into_owned();
        let pr_url = "https://github.com/o/r/pull/99";
        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });

        let detail = review::parse_detail(
            &serde_json::json!({
                "number": 99,
                "state": "OPEN",
                "author": { "login": "me" },
                "createdAt": "2026-12-04T10:05:00Z",
                "url": pr_url,
                "headRefOid": "dddddddddddddddddddddddddddddddddddddddd",
                "mergeable": "MERGEABLE",
                "statusCheckRollup": [{
                    "__typename": "CheckRun",
                    "name": "build",
                    "status": "COMPLETED",
                    "conclusion": "FAILURE",
                    "detailsUrl": "https://github.com/o/r/actions/runs/5/job/50"
                }]
            })
            .to_string(),
            "o",
            "r",
        )
        .unwrap();

        core.update(cx, |core, cx| {
            core.pick_post = Some(recorder.clone());
            core.pr_viewer = Some("me".into());
            core.hosted.insert(
                "hosted-agent-99".into(),
                crate::app_view::agents::Hosted {
                    address: "t99".into(),
                    worktree: bg_worktree.clone(),
                    kind: "codex".into(),
                    pid: None,
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: None,
                    created_ms: 2000,
                    notify_on_complete: true,
                },
            );
            let watch = core.pr_watch.entry(pr_url);
            watch.auto_fix = true;
            watch.worktree_path = Some(bg_worktree.clone());
            watch.agent_id = None;
            core.act_on_pr(pr_url, &detail, None, cx);
        });

        eventually(cx, "tell_agent resolved missing agent_id and delivered", |cx| {
            let sent_len = recorder.sent.lock().len();
            core.read_with(cx, |core, _| {
                sent_len == 1
                    && core.pr_watch.get(pr_url).agent_id.as_deref() == Some("hosted-agent-99")
            })
        });

        let sent = recorder.sent.lock();
        assert_eq!(sent[0].0, "hosted-agent-99");
        assert!(sent[0].1.contains("build"));
    }

    #[gpui_kit::test]
    fn branch_owned_worktree_beats_transcript_mention_in_another_worktree(cx: &mut TestAppContext) {
        use tempest_core::session_state::OpenPrState;
        use tempest_core::worktree::Worktree;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let wt_a = scratch._dir.path().join("wt-a").to_string_lossy().into_owned();
        let wt_b = scratch._dir.path().join("wt-b").to_string_lossy().into_owned();
        let pr_url = "https://github.com/o/r/pull/12";

        core.update(cx, |core, cx| {
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            for (id, path) in [("wt-a", &wt_a), ("wt-b", &wt_b)] {
                core.worktrees.entry(repo_id.clone()).or_default().push(Worktree {
                    id: id.into(),
                    name: id.into(),
                    path: path.clone(),
                    repo_path: repo_path.clone(),
                    title: None,
                });
            }
            core.hosted.insert(
                "agent-a".into(),
                crate::app_view::agents::Hosted {
                    address: "t1".into(),
                    worktree: wt_a.clone(),
                    kind: "claude".into(),
                    pid: None,
                    state: None,
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: None,
                    created_ms: 100,
                    notify_on_complete: true,
                },
            );
            core.hosted.insert(
                "agent-b".into(),
                crate::app_view::agents::Hosted {
                    address: "t2".into(),
                    worktree: wt_b.clone(),
                    kind: "claude".into(),
                    pid: None,
                    state: None,
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: None,
                    created_ms: 200,
                    notify_on_complete: true,
                },
            );
            // Worktree A's session opened PR #12, while worktree B has it
            // explicitly linked (`linked: true`): worktree B owns it for both
            // worktree resolution and PR defaults.
            core.pr_work.pr_origin_agent.insert(pr_url.into(), (wt_a.clone(), "agent-a".into()));
            core.panel_prs.insert(wt_a.clone(), vec![pr_url.into()]);
            core.remember_pr(
                &wt_b,
                OpenPrState { bookmark_name: None, pr_url: pr_url.into(), linked: true },
                cx,
            );
            core.pr_viewer = Some("me".into());
            core.config.pr_defaults = Some(PrDefaultsConfig {
                auto_fix: Some(true),
                merge_when_ready: None,
                auto_archive: Some(true),
                since: Some("2026-12-04T10:00:00.000Z".into()),
            });
            core.apply_pr_defaults(pr_url, &pr(12, "me", "2026-12-04T10:05:00Z"), cx);
        });

        core.read_with(cx, |core, _| {
            let watch = core.pr_watch.get(pr_url);
            assert_eq!(watch.worktree_path.as_deref(), Some(wt_b.as_str()));
            assert_eq!(watch.agent_id.as_deref(), Some("agent-b"));
        });
    }

    #[gpui_kit::test]
    fn review_fixes_rename_host_forget_dead_tab_reopen_and_origin_refinement(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::pane::{Pane, PaneNode, PaneTab};
        use tempest_core::session_state::OpenPrState;
        use tempest_core::types::PaneTabKind;
        use tempest_core::worktree::Worktree;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let old_wt = scratch._dir.path().join("old-wt").to_string_lossy().into_owned();
        let new_wt = scratch._dir.path().join("new-wt").to_string_lossy().into_owned();
        let pr_url = "https://github.com/o/r/pull/55";

        // F2: Renaming a worktree migrates Watch.worktree_path as well as discovery maps.
        core.update(cx, |core, cx| {
            core.remember_pr(
                &old_wt,
                OpenPrState { bookmark_name: None, pr_url: pr_url.into(), linked: false },
                cx,
            );
            let watch = core.pr_watch.entry(pr_url);
            watch.auto_fix = true;
            watch.worktree_path = Some(old_wt.clone());
            core.rename_pr_watch_worktree(&old_wt, &new_wt, cx);
        });
        core.read_with(cx, |core, _| {
            assert_eq!(core.pr_watch.get(pr_url).worktree_path.as_deref(), Some(new_wt.as_str()));
            assert!(core.worktree_pr_state(&old_wt).is_none());
            assert_eq!(core.worktree_pr_state(&new_wt).map(|p| p.pr_url.as_str()), Some(pr_url));
        });

        // F3: Forgetting PR worktree state clears discovered_pr_states (used by host cleanup too).
        core.update(cx, |core, _| core.forget_pr_worktree_state(&new_wt));
        core.read_with(cx, |core, _| {
            assert!(core.worktree_pr_state(&new_wt).is_none());
        });

        // F5/F10: A live hosted agent beats a dead saved tab in the same unhydrated worktree.
        let wt_live = scratch._dir.path().join("wt-live").to_string_lossy().into_owned();
        core.update(cx, |core, _| {
            let mut dead_tab = PaneTab::new(PaneTabKind::Claude, "Claude");
            dead_tab.terminal_id = Some("dead-tab-1".into());
            core.session
                .as_mut()
                .unwrap()
                .save_pane_state(&wt_live, PaneNode::Leaf(Pane::new(Some(dead_tab))).to_state());
            core.hosted.insert(
                "live-hosted-2".into(),
                crate::app_view::agents::Hosted {
                    address: "t22".into(),
                    worktree: wt_live.clone(),
                    kind: "codex".into(),
                    pid: None,
                    state: None,
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: None,
                    created_ms: 500,
                    notify_on_complete: true,
                },
            );
            assert_eq!(core.pr_agent_terminal(pr_url, &wt_live).as_deref(), Some("live-hosted-2"));
        });

        // F6: When Create PR / Link PR (`linked: true`) auto-assigned agent 1,
        // later transcript discovery for agent 2 in the same worktree refines
        // watch.agent_id.
        let wt_multi = scratch._dir.path().join("wt-multi").to_string_lossy().into_owned();
        let pr_multi = "https://github.com/o/r/pull/66";
        core.update(cx, |core, cx| {
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            core.worktrees.entry(repo_id).or_default().push(Worktree {
                id: "wt-multi".into(),
                name: "wt-multi".into(),
                path: wt_multi.clone(),
                repo_path,
                title: None,
            });
            for (id, created_ms) in [("multi-1", 100), ("multi-2", 200)] {
                core.hosted.insert(
                    id.into(),
                    crate::app_view::agents::Hosted {
                        address: id.into(),
                        worktree: wt_multi.clone(),
                        kind: "claude".into(),
                        pid: None,
                        state: None,
                        labelled_at: 0,
                        turn: 0,
                        seen_turn: 0,
                        session: None,
                        instance: None,
                        created_ms,
                        notify_on_complete: true,
                    },
                );
            }
            core.remember_pr(
                &wt_multi,
                OpenPrState { bookmark_name: None, pr_url: pr_multi.into(), linked: true },
                cx,
            );
            core.pr_viewer = Some("me".into());
            core.config.pr_defaults = Some(PrDefaultsConfig {
                auto_fix: Some(true),
                merge_when_ready: None,
                auto_archive: None,
                since: Some("2026-12-04T10:00:00.000Z".into()),
            });
            core.apply_pr_defaults(pr_multi, &pr(66, "me", "2026-12-04T10:05:00Z"), cx);
            assert_eq!(core.pr_watch.get(pr_multi).agent_id.as_deref(), Some("multi-1"));

            // Transcript discovery now identifies `multi-2` as the PR creator.
            core.record_panel_prs(&wt_multi, &[pr_multi.into()], Some("multi-2"), cx);
            assert_eq!(core.pr_watch.get(pr_multi).agent_id.as_deref(), Some("multi-2"));
        });

        // F7/F11: A reopened PR with a fresh Open status is NOT classified as
        // done even when an older persisted watch had `finished = true`.
        let reopened_url = "https://github.com/o/r/pull/70";
        core.update(cx, |core, _| {
            core.pr_watch.entry(reopened_url).finish();
            assert!(
                core.pr_is_done(reopened_url),
                "finished without fetched status counts as done"
            );
            core.pr_statuses.insert(
                reopened_url.into(),
                (std::time::Instant::now(), Some(pr(70, "me", "2026-12-04T10:05:00Z"))),
            );
            assert!(
                !core.pr_is_done(reopened_url),
                "fresh Open status overrides older finished flag"
            );
        });
    }

    /// A branch of the same name in another repository does not make a worktree
    /// the pull request's.
    #[gpui_kit::test]
    fn a_pull_request_is_matched_to_its_branch_only_in_its_own_repository(cx: &mut TestAppContext) {
        use super::super::test_support::git;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let branch = "feature/login";
        git(&scratch.repo, &["checkout", "-q", "-b", branch]);
        git(&scratch.repo, &["remote", "add", "origin", "https://github.com/mirror/mobile"]);
        let pushed_to = "git@github.com:Acme/Mobile.git";
        git(&scratch.repo, &["remote", "set-url", "--push", "origin", pushed_to]);
        core.update(cx, |core, cx| core.refresh_sidebar_info(cx));
        eventually(cx, "the branch and remotes are read", |cx| {
            core.read_with(cx, |core, _| {
                let info = core.sidebar_info.get(&scratch.worktree);
                info.is_some_and(|info| info.bookmark_name.as_deref() == Some(branch))
                    && core
                        .pushed_branches
                        .values()
                        .any(|it| matches!(it.to, PushTarget::Known { .. }))
            })
        });
        core.update(cx, |core, cx| {
            let found = |core: &super::AppCore, owner: &str, repo: &str| {
                let mut detail = pr(7, "me", "2026-12-04T10:05:00Z");
                (detail.owner, detail.repo) = (owner.to_owned(), repo.to_owned());
                detail.head_ref_name = branch.to_owned();
                let url = format!("https://github.com/{owner}/{repo}/pull/7");
                core.pr_worktree_path_for_detail(&url, Some(&detail))
            };
            assert_eq!(found(core, "acme", "server"), None);
            assert_eq!(found(core, "acme", "mobile").as_ref(), Some(&scratch.worktree));
            // As Jujutsu shows a bookmark that has moved.
            let shown = |core: &mut super::AppCore, name: String| {
                core.sidebar_info.get_mut(&scratch.worktree).unwrap().bookmark_name = Some(name);
            };
            shown(core, format!("{branch}*"));
            assert_eq!(found(core, "acme", "mobile").as_ref(), Some(&scratch.worktree));
            shown(core, branch.to_owned());
            // Not known yet: no reason to take it for that one.
            let repos = std::mem::take(&mut core.pushed_branches);
            assert_eq!(found(core, "acme", "mobile"), None);
            core.pushed_branches = repos;

            // Neither a mentioned PR nor one matched only by its branch gets
            // defaults; only a PR opened by a session in the worktree (or
            // explicitly opened/linked) does.
            core.pr_viewer = Some("me".into());
            core.config.pr_defaults = Some(PrDefaultsConfig {
                auto_fix: Some(true),
                merge_when_ready: Some(true),
                auto_archive: None,
                since: Some("2026-12-04T10:00:00.000Z".into()),
            });
            for (number, opened_by_session) in [(8, false), (9, false), (10, true)] {
                let mut detail = pr(number, "me", "2026-12-04T10:05:00Z");
                (detail.owner, detail.repo) = ("acme".to_owned(), "mobile".to_owned());
                detail.head_ref_name = branch.to_owned();
                let url = format!("https://github.com/acme/mobile/pull/{number}");
                if number == 8 {
                    core.note_mentioned_prs(std::slice::from_ref(&url), cx);
                } else if opened_by_session {
                    core.panel_prs.entry(scratch.worktree.clone()).or_default().push(url.clone());
                }
                core.apply_pr_defaults(&url, &detail, cx);
                let watch = core.pr_watch.get(&url);
                assert_eq!(
                    (watch.auto_fix, watch.merge_when_ready),
                    (opened_by_session, opened_by_session)
                );
            }
        });
        // A fork's branch is not the original's, though that is a remote too.
        let original = "https://github.com/original/mobile";
        git(&scratch.repo, &["remote", "add", "upstream", original]);
        git(&scratch.repo, &["update-ref", &format!("refs/remotes/upstream/{branch}"), "HEAD"]);
        git(&scratch.repo, &["config", &format!("branch.{branch}.remote"), "origin"]);
        let merge = format!("refs/heads/{branch}");
        git(&scratch.repo, &["config", &format!("branch.{branch}.merge"), &merge]);
        let applied = core.update(cx, |core, cx| {
            core.refresh_sidebar_info(cx);
            core.sidebar_info_gen
        });
        eventually(cx, "the remotes are read again", |cx| {
            core.read_with(cx, |core, _| core.sidebar_info_applied_gen >= applied)
        });
        core.read_with(cx, |core, _| {
            let found = |owner: &str| {
                let mut detail = pr(10, "me", "2026-12-04T10:05:00Z");
                (detail.owner, detail.repo) = (owner.to_owned(), "mobile".to_owned());
                detail.head_ref_name = branch.to_owned();
                let url = format!("https://github.com/{owner}/mobile/pull/10");
                core.pr_worktree_path_for_detail(&url, Some(&detail))
            };
            assert_eq!((found("original"), found("acme")), (None, Some(scratch.worktree.clone())));
        });
        // One whose remotes can no longer be read is of no repository.
        std::fs::rename(scratch.repo.join(".git"), scratch.repo.join("gone")).unwrap();
        core.update(cx, |core, cx| core.refresh_sidebar_info(cx));
        eventually(cx, "the remotes are forgotten", |cx| {
            core.read_with(cx, |core, _| {
                core.pushed_branches.values().all(|it| it.to == PushTarget::Unread)
            })
        });
    }

    /// Host worktrees are included in branch lookup and ambiguity counting even
    /// before `discover_branch_prs` has run (or when it failed).
    #[gpui_kit::test]
    fn a_host_worktree_is_matched_and_counted_by_its_branch_without_branch_scan(
        cx: &mut TestAppContext,
    ) {
        use crate::app_view::core::PushedBranch;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let branch = "feature/login";
        let host_a = core.update(cx, |core, _| core.host_folders.add("box", "/srv/app-a").unwrap());
        let host_b = core.update(cx, |core, _| core.host_folders.add("box", "/srv/app-b").unwrap());
        let pushed = |slug: &str| PushedBranch {
            name: Some(branch.into()),
            to: PushTarget::Known { slugs: vec![slug.to_owned()], branch: Some(branch.into()) },
        };
        let lookup = |core: &super::AppCore, owner: &str, repo: &str| {
            let mut detail = pr(11, "me", "2026-12-04T10:05:00Z");
            (detail.owner, detail.repo) = (owner.to_owned(), repo.to_owned());
            detail.head_ref_name = branch.to_owned();
            let url = format!("https://github.com/{owner}/{repo}/pull/11");
            core.pr_worktree_path_for_detail(&url, Some(&detail))
        };

        core.update(cx, |core, _| {
            // Host worktree alone on `acme/demo` is matched even with no branch scan.
            core.pushed_branches.insert(host_a.clone(), pushed("acme/demo"));
            assert_eq!(lookup(core, "acme", "demo").as_deref(), Some(host_a.as_str()));
            assert_eq!(lookup(core, "me", "demo"), None);

            // Adding a local worktree on the same branch of the same repository
            // makes the match ambiguous so the local worktree is not wrongly chosen.
            core.sidebar_info.entry(scratch.worktree.clone()).or_default().bookmark_name =
                Some(branch.into());
            core.pushed_branches.insert(scratch.worktree.clone(), pushed("acme/demo"));
            assert_eq!(lookup(core, "acme", "demo"), None);

            // When the host branch is pushed to a fork, each repository has one match.
            core.pushed_branches.insert(host_a.clone(), pushed("me/demo"));
            assert_eq!(lookup(core, "acme", "demo").as_deref(), Some(scratch.worktree.as_str()));
            assert_eq!(lookup(core, "me", "demo").as_deref(), Some(host_a.as_str()));

            // Two host worktrees on the same branch of the same fork are ambiguous.
            core.pushed_branches.insert(host_b.clone(), pushed("me/demo"));
            assert_eq!(lookup(core, "me", "demo"), None);

            // Forgetting the removed host worktree clears its pushed-branch state.
            core.forget_pr_worktree_state(&host_b);
            assert_eq!(lookup(core, "me", "demo").as_deref(), Some(host_a.as_str()));
        });
    }

    /// Wrong pull requests saved for a host worktree wait for that host's
    /// transcripts (not local transcripts alone) before being let go.
    #[gpui_kit::test]
    fn a_host_worktrees_wrong_pull_request_waits_for_host_transcripts_then_is_let_go(
        cx: &mut TestAppContext,
    ) {
        use crate::app_view::core::PushedBranch;
        use tempest_core::session_state::OpenPrState;

        let (_scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        let host_wt = core.update(cx, |core, _| core.host_folders.add("box", "/srv/app").unwrap());
        let url = "https://github.com/acme/demo/pull/42";
        core.update(cx, |core, cx| {
            let mut detail = pr(42, "me", "2026-12-04T10:05:00Z");
            (detail.owner, detail.repo) = ("acme".into(), "demo".into());
            detail.head_ref_name = "topic".into();
            core.pr_statuses.insert(url.into(), (std::time::Instant::now(), Some(detail)));
            core.pushed_branches.insert(
                host_wt.clone(),
                PushedBranch {
                    name: Some("topic".into()),
                    to: PushTarget::Known {
                        slugs: vec!["me/demo".into()],
                        branch: Some("topic".into()),
                    },
                },
            );
            core.remember_pr(
                &host_wt,
                OpenPrState { bookmark_name: None, pr_url: url.into(), linked: false },
                cx,
            );
            let watch = core.pr_watch.entry(url);
            watch.auto_fix = true;
            watch.merge_when_ready = true;
            watch.worktree_path = Some(host_wt.clone());

            // Local transcripts caught up, but host transcripts not read yet: keep it.
            core.pr_work.transcripts_behind = Some(Default::default());
            core.let_go_of_others_prs(cx);
            assert!(core.worktree_pr_state(&host_wt).is_some());
            assert!(core.pr_watch.get(url).auto_fix);

            // Host transcript scan still behind on this worktree: still keep it.
            core.pr_work.host_transcripts_behind.insert("box".into(), [host_wt.clone()].into());
            core.let_go_of_others_prs(cx);
            assert!(core.worktree_pr_state(&host_wt).is_some());
            assert!(core.pr_watch.get(url).auto_fix);

            // An earlier idle scan must not clear the PR once a new unscanned
            // host session is running in that worktree.
            core.pr_work.host_transcripts_behind.insert("box".into(), Default::default());
            core.hosted.insert(
                "box/t1".into(),
                crate::app_view::agents::Hosted {
                    address: "box/t1".into(),
                    kind: "claude".into(),
                    worktree: host_wt.clone(),
                    pid: None,
                    state: None,
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: Some("sess-new".into()),
                    instance: None,
                    created_ms: 0,
                    notify_on_complete: false,
                },
            );
            core.let_go_of_others_prs(cx);
            assert!(core.worktree_pr_state(&host_wt).is_some());
            assert!(core.pr_watch.get(url).auto_fix);

            // Once that host session's transcript has been read to EOF without
            // opening the PR, let go of the other repository's PR.
            core.pr_work.scanned_host_sessions.insert((
                host_wt.clone(),
                super::InsightsAgentKind::Claude,
                "sess-new".into(),
            ));
            core.let_go_of_others_prs(cx);
            assert!(core.worktree_pr_state(&host_wt).is_none());
            assert!(!core.pr_watch.get(url).auto_fix);
            assert!(!core.pr_watch.get(url).merge_when_ready);
        });
    }

    /// End-to-end host branch reading, counting, and fork-aware `discover_branch_prs`
    /// over a real `ScratchHost`.
    #[gpui_kit::test]
    fn host_worktree_branch_matching_and_fork_scan_over_scratch_host(cx: &mut TestAppContext) {
        use super::super::test_support::git;
        use crate::host_fs::test_support::ScratchHost;
        use tempest_term::hosted::SessionHost;

        let Some(host) = ScratchHost::start_with_isolated_home("pr-watch") else {
            eprintln!("skipped: hc is not installed");
            return;
        };

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());

        // Local worktree on `topic` pushed to `acme/demo`.
        git(&scratch.repo, &["checkout", "-q", "-b", "topic"]);
        git(&scratch.repo, &["remote", "add", "origin", "https://github.com/acme/demo.git"]);

        // Host worktree on `topic` initially pushed to `acme/demo`.
        let far = tempfile::tempdir().unwrap();
        let host_repo = far.path().canonicalize().unwrap().join("work");
        std::fs::create_dir_all(&host_repo).unwrap();
        git(&host_repo, &["init", "-q", "-b", "topic"]);
        git(
            &host_repo,
            &[
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        git(&host_repo, &["remote", "add", "origin", "https://github.com/acme/demo.git"]);
        let host_dir = host_repo.to_string_lossy().into_owned();

        let gh = scratch.config.join("fake-gh-host-branch-scan");
        write_executable(
            &gh,
            r#"#!/bin/sh
case "$*" in
  *"pr list"*"--repo acme/demo"*)
    printf '[{"number":7,"url":"https://github.com/acme/demo/pull/7","title":"Upstream","state":"OPEN","isDraft":false,"headRefName":"topic","isCrossRepository":false}]\n'
    ;;
  *)
    printf '[]\n'
    ;;
esac
"#,
        );

        let machines = host.client.machines().unwrap();
        let machine_name = host.machine.clone();
        let host_wt = core.update(cx, |core, _| {
            core.host = Some(SessionHost::from_client(host.client.clone()));
            core.machines = machines;
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            core.host_folders.add(&host.machine, &host_dir).unwrap()
        });

        let refresh_and_wait = |cx: &mut gpui_kit::VisualTestContext| {
            let (local_gen, host_gen) = core.update(cx, |core, cx| {
                core.refresh_sidebar_info(cx);
                (
                    core.sidebar_info_gen,
                    core.host_sidebar_gen.get(&machine_name).copied().unwrap_or(0),
                )
            });
            eventually(cx, "sidebar refresh reads local and host branches", |cx| {
                core.read_with(cx, |core, _| {
                    core.sidebar_info_applied_gen >= local_gen
                        && core.host_sidebar_applied_gen.get(&machine_name).copied().unwrap_or(0)
                            >= host_gen
                })
            });
        };
        let lookup = |core: &super::AppCore, owner: &str| {
            let mut detail = pr(7, "me", "2026-12-04T10:05:00Z");
            (detail.owner, detail.repo) = (owner.to_owned(), "demo".to_owned());
            detail.head_ref_name = "topic".to_owned();
            let url = format!("https://github.com/{owner}/demo/pull/7");
            core.pr_worktree_path_for_detail(&url, Some(&detail))
        };

        // Before the connected host's first probe has applied, even if the local
        // worktree's branch is already populated, lookup must not claim the local
        // worktree as unique.
        core.update(cx, |core, _| {
            core.sidebar_info.entry(scratch.worktree.clone()).or_default().bookmark_name =
                Some("topic".into());
            core.pushed_branches.insert(
                scratch.worktree.clone(),
                crate::app_view::core::PushedBranch {
                    name: Some("topic".into()),
                    to: PushTarget::Known {
                        slugs: vec!["acme/demo".into()],
                        branch: Some("topic".into()),
                    },
                },
            );
            assert_eq!(lookup(core, "acme"), None);
        });

        // Both local and host are on `topic` of `acme/demo`: ambiguous without branch scan.
        refresh_and_wait(cx);
        core.read_with(cx, |core, _| {
            assert_eq!(lookup(core, "acme"), None);
        });

        // Switch local off `topic`: host worktree is matched alone without `discover_branch_prs`.
        git(&scratch.repo, &["checkout", "-q", "-b", "other"]);
        refresh_and_wait(cx);
        core.read_with(cx, |core, _| {
            assert_eq!(lookup(core, "acme").as_deref(), Some(host_wt.as_str()));
        });

        // Push host branch to a fork: no longer matches `acme/demo`, matches `me/demo`,
        // and `discover_branch_prs` does not pick up `acme/demo`'s PR #7.
        git(&host_repo, &["remote", "add", "fork", "https://github.com/me/demo.git"]);
        git(&host_repo, &["config", "branch.topic.pushRemote", "fork"]);
        refresh_and_wait(cx);
        core.read_with(cx, |core, _| {
            assert_eq!(lookup(core, "acme"), None);
            assert_eq!(lookup(core, "me").as_deref(), Some(host_wt.as_str()));
        });
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "host branch scan settles on fork", |cx| {
            core.read_with(cx, |core, _| {
                core.pr_work.scanning_branches == 0
                    && core.discovered_branch_heads.get(&host_wt) == Some(&Some("topic".into()))
            })
        });
        core.read_with(cx, |core, _| {
            assert!(core.sidebar_open_prs(&host_wt).is_empty());
        });

        // Point the host branch back to `origin`: `discover_branch_prs` now matches PR #7.
        git(&host_repo, &["config", "branch.topic.pushRemote", "origin"]);
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "host branch scan matches origin PR", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_open_prs(&host_wt).iter().any(|pr| pr.number == 7)
            })
        });
    }

    /// One saved for a worktree before it was known where its branch goes is let
    /// go of, with its feedback, unless the user chose it or a session opened it.
    #[gpui_kit::test]
    fn a_pull_request_of_another_repository_is_let_go_of(cx: &mut TestAppContext) {
        use crate::app_view::core::PushedBranch;
        use tempest_core::pr::detail::{BranchPr, PrState};
        use tempest_core::session_state::OpenPrState;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let topic_to = |to| PushedBranch { name: Some("topic".into()), to };
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        let wt = scratch.worktree.clone();
        let url = |number: u64| format!("https://github.com/acme/demo/pull/{number}");
        let goes_to = |slug: &str| PushTarget::Known {
            slugs: vec![slug.to_owned()],
            branch: Some("topic".to_owned()),
        };
        let set_up = |core: &mut super::AppCore,
                      linked: bool,
                      cx: &mut gpui_kit::Context<super::AppCore>| {
            let found = |number| BranchPr {
                number,
                url: url(number),
                title: "Topic".into(),
                state: PrState::Open,
            };
            let listed = super::DiscoveredBranchPrs {
                head: Some("topic".into()),
                scanned_at: std::time::Instant::now(),
                prs: vec![found(1), found(2)],
                is_review_checkout: false,
            };
            core.discovered_branch_prs.insert(wt.clone(), listed);
            core.pr_work.transcripts_behind = Some(Default::default());
            core.panel_prs.clear();
            let saved = OpenPrState { bookmark_name: None, pr_url: url(1), linked };
            core.remember_pr(&wt, saved, cx);
            // The second one is from the same branch, into another.
            for number in [1, 2] {
                let mut detail = pr(number, "me", "2026-12-04T10:05:00Z");
                (detail.owner, detail.repo) = ("acme".into(), "demo".into());
                detail.head_ref_name = "topic".into();
                core.pr_statuses.insert(url(number), (std::time::Instant::now(), Some(detail)));
                let watch = core.pr_watch.entry(&url(number));
                (watch.auto_fix, watch.agent_id) = (true, Some("t-1".into()));
                watch.merge_when_ready = true;
                watch.worktree_path = Some(wt.clone());
            }
        };
        let state = |core: &super::AppCore| {
            let is_told = |number| core.pr_watch.get(&url(number)).agent_id.is_some();
            let listed = core.discovered_branch_prs.get(&wt).map_or(0, |found| found.prs.len());
            for number in [1, 2] {
                let is_merged = core.pr_watch.get(&url(number)).merge_when_ready;
                assert_eq!(is_merged, is_told(number));
            }
            let told = usize::from(is_told(1)) + usize::from(is_told(2));
            assert_eq!(listed, told, "shown as long as it is told of");
            (core.worktree_pr_state(&wt).is_some(), is_told(1), is_told(2))
        };
        core.update(cx, |core, cx| {
            let kept = [goes_to("acme/demo"), PushTarget::Unknown, PushTarget::Unread];
            for target in kept {
                set_up(core, false, cx);
                core.pushed_branches.insert(wt.clone(), topic_to(target));
                core.let_go_of_others_prs(cx);
                assert_eq!(state(core), (true, true, true));
            }
            core.pushed_branches.insert(wt.clone(), topic_to(goes_to("me/demo")));
            // Until it is known what the sessions opened, it is kept, but nothing
            // is said of it.
            for behind in [None, Some([wt.clone()].into())] {
                core.pr_work.transcripts_behind = behind;
                core.let_go_of_others_prs(cx);
                assert_eq!(state(core), (true, true, true));
                let mut detail = core.pr_statuses[&url(1)].1.clone().unwrap();
                detail.mergeable = Mergeable::Conflicting;
                core.act_on_pr(&url(1), &detail, None, cx);
                assert!(!core.pr_work.telling.contains_key(&url(1)));
                assert!(core.pr_work.fix_trouble.is_empty());
            }
            set_up(core, true, cx);
            core.let_go_of_others_prs(cx);
            assert_eq!(state(core), (true, true, false), "the user chose it");
            set_up(core, false, cx);
            core.panel_prs.insert(wt.clone(), vec![url(1)]);
            core.let_go_of_others_prs(cx);
            assert_eq!(state(core), (true, true, false), "a session opened it");
            for target in
                [goes_to("me/demo"), PushTarget::Known { slugs: Vec::new(), branch: None }]
            {
                set_up(core, false, cx);
                core.pushed_branches.insert(wt.clone(), topic_to(target));
                core.let_go_of_others_prs(cx);
                assert_eq!(state(core), (false, false, false));
            }
            // Nor is one merged that was watched for no worktree, or not at all yet.
            set_up(core, false, cx);
            core.pr_watch.entry(&url(1)).worktree_path = None;
            let telling = core.pr_work.start_tell(&url(1));
            assert!(telling.is_some());
            core.let_go_of_others_prs(cx);
            assert!(!core.pr_watch.get(&url(1)).merge_when_ready);
            assert!(core.pr_work.telling.contains_key(&url(1)), "so it is not told twice");
            set_up(core, false, cx);
            core.pr_watch.prs.remove(&url(1));
            core.let_go_of_others_prs(cx);
            core.pr_viewer = Some("me".into());
            core.config.pr_defaults = Some(tempest_core::config::PrDefaultsConfig {
                merge_when_ready: Some(true),
                since: Some("2026-12-04T10:00:00Z".into()),
                ..Default::default()
            });
            let detail = core.pr_statuses[&url(1)].1.clone().unwrap();
            // Also after a restart: what is saved says so.
            let saved = serde_json::to_string(&core.pr_watch.get(&url(1))).unwrap();
            core.pr_watch.prs.insert(url(1), serde_json::from_str(&saved).unwrap());
            core.apply_pr_defaults(&url(1), &detail, cx);
            assert!(!core.pr_watch.get(&url(1)).merge_when_ready, "it is nobody's");
            let linked = OpenPrState { bookmark_name: None, pr_url: url(1), linked: true };
            core.remember_pr(&wt, linked, cx);
            core.apply_pr_defaults(&url(1), &detail, cx);
            assert!(core.pr_watch.get(&url(1)).merge_when_ready, "the user chose it since");
            core.config.pr_defaults = None;
            // With the session whose transcript could not be read closed, there is
            // nothing left to wait for.
            set_up(core, false, cx);
            core.pr_work.transcripts_behind = Some([wt.clone()].into());
            core.discover_session_prs(cx);
            assert_eq!(state(core), (false, false, false));
            // One left out of the list that could not be read is asked about again.
            // Also where the branch goes to the repository it is into: it may be
            // from a fork.
            set_up(core, false, cx);
            core.pushed_branches.insert(wt.clone(), topic_to(goes_to("acme/demo")));
            core.pr_watch.entry(&url(1)).dismissed = true;
            for (ago, is_asked) in [(0, false), (200, true)] {
                let asked = std::time::Instant::now() - std::time::Duration::from_secs(ago);
                core.pr_statuses.insert(url(1), (asked, None));
                core.let_go_of_others_prs(cx);
                assert_eq!(core.pr_work.is_polling(&url(1)), is_asked);
            }
        });
    }

    /// Fork matching compares the full `owner/repo` while still keeping a fork
    /// that was renamed on GitHub (and holding off on transient lookup errors).
    #[gpui_kit::test]
    fn fork_matching_distinguishes_same_account_repos_and_keeps_renamed_forks(
        cx: &mut TestAppContext,
    ) {
        use crate::app_view::core::PushedBranch;
        use std::os::unix::fs::PermissionsExt;
        use tempest_core::session_state::OpenPrState;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        let gh = scratch.config.join("fake-gh-fork-rename");
        std::fs::write(
            &gh,
            r#"#!/bin/sh
case "$1 $2 $3" in
  "repo view me/demo")
    echo '{"nameWithOwner": "Me/demo"}'
    ;;
  "repo view me/old-demo")
    echo '{"nameWithOwner": "Me/new-demo"}'
    ;;
  "repo view me/flaky-demo")
    echo "HTTP 500: Internal Server Error" >&2
    exit 1
    ;;
  "repo view me/private-demo")
    echo "GraphQL: Could not resolve to a Repository with the name 'me/private-demo'. (repository)" >&2
    exit 1
    ;;
  *)
    exit 1
    ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let wt = scratch.worktree.clone();
        let pr_url = "https://github.com/acme/demo/pull/42".to_owned();
        let seed_fork_pr = |core: &mut super::AppCore,
                            push_slug: &str,
                            head_repo: Option<&str>,
                            cx: &mut gpui_kit::Context<super::AppCore>| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            core.pr_work.transcripts_behind = Some(Default::default());
            core.panel_prs.clear();
            core.pushed_branches.insert(
                wt.clone(),
                PushedBranch {
                    name: Some("topic".into()),
                    to: PushTarget::Known {
                        slugs: vec![push_slug.to_owned()],
                        branch: Some("topic".into()),
                    },
                },
            );
            let mut detail = pr(42, "me", "2026-12-04T10:05:00Z");
            (detail.owner, detail.repo) = ("acme".into(), "demo".into());
            detail.head_ref_name = "topic".into();
            detail.is_cross_repository = true;
            detail.head_owner = "Me".into();
            detail.head_repo = head_repo.map(str::to_owned);
            core.pr_statuses.insert(pr_url.clone(), (std::time::Instant::now(), Some(detail)));
            core.remember_pr(
                &wt,
                OpenPrState { bookmark_name: None, pr_url: pr_url.clone(), linked: false },
                cx,
            );
            let watch = core.pr_watch.entry(&pr_url);
            (watch.auto_fix, watch.agent_id) = (true, Some("t-1".into()));
            watch.merge_when_ready = true;
            watch.worktree_path = Some(wt.clone());
        };

        // 1. Another repository of the same account (`me/other-demo` vs `me/demo`):
        // held while checking for a rename, then dropped once GitHub confirms `me/demo`.
        core.update(cx, |core, cx| {
            seed_fork_pr(core, "me/demo", Some("me/other-demo"), cx);
            core.let_go_of_others_prs(cx);
            assert!(
                core.worktree_pr_state(&wt).is_some(),
                "held as NotYetKnown while checking if fork was renamed"
            );
        });
        eventually(cx, "same-account other repo is let go of after resolution", |cx| {
            core.read_with(cx, |core, _| {
                core.worktree_pr_state(&wt).is_none()
                    && core.pr_watch.get(&pr_url).agent_id.is_none()
            })
        });

        // 2. Fork renamed on GitHub (`me/old-demo` -> `me/new-demo`): kept once resolved.
        core.update(cx, |core, cx| {
            seed_fork_pr(core, "me/old-demo", Some("me/new-demo"), cx);
            core.let_go_of_others_prs(cx);
        });
        eventually(cx, "renamed fork resolves to canonical slug", |cx| {
            core.read_with(cx, |core, _| {
                core.pr_work.repo_slugs.canonical("me/old-demo") == Some("me/new-demo")
            })
        });
        core.read_with(cx, |core, _| {
            let detail = core.pr_statuses[&pr_url].1.as_ref().unwrap();
            assert_eq!(core.pr_standing(&wt, &pr_url, detail), super::PrStanding::Its);
            assert!(core.worktree_pr_state(&wt).is_some());
            assert_eq!(core.pr_watch.get(&pr_url).agent_id.as_deref(), Some("t-1"));
        });

        // 3. Transient `gh` error keeps the PR held (`NotYetKnown`) instead of dropping it.
        core.update(cx, |core, cx| {
            seed_fork_pr(core, "me/flaky-demo", Some("me/other-demo"), cx);
            core.let_go_of_others_prs(cx);
        });
        eventually(cx, "transient lookup failure recorded", |cx| {
            core.read_with(cx, |core, _| {
                core.pr_work.repo_slugs.failed.contains_key("me/flaky-demo")
            })
        });
        core.read_with(cx, |core, _| {
            let detail = core.pr_statuses[&pr_url].1.as_ref().unwrap();
            assert_eq!(core.pr_standing(&wt, &pr_url, detail), super::PrStanding::NotYetKnown);
            assert!(core.worktree_pr_state(&wt).is_some());
        });

        // 4. Inaccessible private fork ("Could not resolve to a Repository") also stays
        // held (`NotYetKnown`) instead of dropping a saved watch on lost visibility.
        core.update(cx, |core, cx| {
            seed_fork_pr(core, "me/private-demo", Some("me/new-demo"), cx);
            core.let_go_of_others_prs(cx);
        });
        eventually(cx, "inaccessible private lookup recorded", |cx| {
            core.read_with(cx, |core, _| {
                core.pr_work.repo_slugs.failed.contains_key("me/private-demo")
            })
        });
        core.read_with(cx, |core, _| {
            let detail = core.pr_statuses[&pr_url].1.as_ref().unwrap();
            assert_eq!(core.pr_standing(&wt, &pr_url, detail), super::PrStanding::NotYetKnown);
            assert!(core.worktree_pr_state(&wt).is_some());
        });

        // 5. Invalid push-target slug (extra path segment) is ruled out immediately
        // instead of waiting forever for a lookup that cannot run.
        core.update(cx, |core, cx| {
            seed_fork_pr(core, "me/old/extra", Some("me/new-demo"), cx);
            let detail = core.pr_statuses[&pr_url].1.as_ref().unwrap();
            assert_eq!(core.pr_standing(&wt, &pr_url, detail), super::PrStanding::Anothers);
            core.let_go_of_others_prs(cx);
            assert!(core.worktree_pr_state(&wt).is_none());
        });

        // 6. Deleted fork (`head_repo: None`) falls back to owner matching immediately.
        core.update(cx, |core, cx| {
            seed_fork_pr(core, "me/deleted-demo", None, cx);
            core.let_go_of_others_prs(cx);
            let detail = core.pr_statuses[&pr_url].1.as_ref().unwrap();
            assert_eq!(core.pr_standing(&wt, &pr_url, detail), super::PrStanding::Its);
            assert!(core.worktree_pr_state(&wt).is_some());
        });
    }

    /// After `jj new` the bookmark is on the change before, which is where its
    /// pull request is looked for.
    #[test]
    fn an_empty_jj_change_goes_by_the_bookmark_before_it() {
        use crate::app_view::core::PushedBranch;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".jj")).unwrap();
        super::super::test_support::git(dir.path(), &["init", "-q", "--bare", ".git-store"]);
        let jj = dir.path().join("jj-fake");
        let script = r#"#!/bin/sh
case "$*" in
*"-r @ "*empty) echo true ;;
*"-r @- "*bookmarks) echo 'topic*' ;;
*"-r @- "*description) echo Topic ;;
*"remote list") echo 'origin https://github.com/me/demo' ;;
*"git root") echo "$PWD/.git-store" ;;
*) exit 1 ;;
esac
"#;
        std::fs::write(&jj, script).unwrap();
        std::fs::set_permissions(&jj, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = tempest_core::config::AppConfig {
            jj_path: Some(jj.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let tools = tempest_core::pr::Tools::new(&config, &Default::default());
        let expected = PushedBranch {
            name: Some("topic".into()),
            to: PushTarget::Known { slugs: vec!["me/demo".into()], branch: Some("topic".into()) },
        };
        assert_eq!(PushedBranch::read(&tools, dir.path(), None), expected);
        assert_eq!(PushedBranch::read(&tools, dir.path(), Some("topic")), expected);
    }

    /// A session that mentions a pull request is not the one that opened it:
    /// its agent is not told of the feedback. One that opened it is.
    #[gpui_kit::test]
    fn a_pull_request_a_session_only_mentions_is_not_its_agents_to_fix(cx: &mut TestAppContext) {
        use crate::session_panel::SessionPanelEvent;
        use tempest_history::insights::service::AgentKind as InsightsAgentKind;

        let (_scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        view.update_in(cx, |app, window, cx| {
            app.session_panel_visible = false;
            app.run_command("session-panel.toggle", window, cx);
        });
        cx.run_until_parked();
        let (panel, local) = view.read_with(cx, |app, _| {
            (app.session_panel.clone().unwrap(), app.selected.clone().unwrap())
        });
        core.update(cx, |core, _| {
            core.pr_viewer = Some("me".into());
            core.config.pr_defaults = Some(PrDefaultsConfig {
                auto_fix: Some(true),
                merge_when_ready: None,
                auto_archive: None,
                since: Some("2026-12-04T10:00:00.000Z".into()),
            });
        });
        let host = core.update(cx, |core, _| core.host_folders.add("box", "/srv/app").unwrap());
        let mut number = 200;
        for worktree in [&local, &host] {
            for (agent, opened) in [
                (None, false),
                (Some(InsightsAgentKind::Pi), true),
                (Some(InsightsAgentKind::Antigravity), true),
                (Some(InsightsAgentKind::Vibe), true),
                (Some(InsightsAgentKind::Claude), true),
                (Some(InsightsAgentKind::Codex), true),
            ] {
                number += 1;
                let url = format!("https://github.com/else/where/pull/{number}");
                panel.update(cx, |_, cx| {
                    cx.emit(SessionPanelEvent::Listed {
                        worktree_path: worktree.clone(),
                        agent,
                        urls: vec![url.clone()],
                    });
                });
                cx.run_until_parked();
                core.update(cx, |core, cx| {
                    let detail = pr(number, "me", "2026-12-04T10:05:00Z");
                    let found = core.pr_worktree_path_for_detail(&url, Some(&detail));
                    assert_eq!(found.as_ref(), opened.then_some(worktree), "{agent:?}");
                    core.apply_pr_defaults(&url, &detail, cx);
                    let watch = core.pr_watch.get(&url);
                    assert_eq!(watch.auto_fix, opened, "{agent:?}");
                    assert_eq!(watch.worktree_path.as_ref(), opened.then_some(worktree));
                });
            }
        }
    }

    #[gpui_kit::test]
    fn ask_fixes_retry_failed_background_polls_inactive_transcripts_pi_mentions_and_visible_panel(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use tempest_core::agents::claude_project_dir_name;
        use tempest_core::pane::{Pane, PaneNode, PaneTab};
        use tempest_core::session_state::OpenPrState;
        use tempest_core::types::PaneTabKind;
        use tempest_core::worktree::Worktree;
        use tempest_history::insights::service::{AgentKind as InsightsAgentKind, Service};

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let bg_wt = scratch._dir.path().join("retry-wt").to_string_lossy().into_owned();
        let pr_failed = "https://github.com/o/r/pull/101";
        let pr_no_viewer = "https://github.com/o/r/pull/102";

        let gh = scratch.config.join("fake-gh-ask");
        write_executable(
            &gh,
            r#"#!/bin/sh
case "$*" in
  "api user --jq .login")
    printf 'me\n'
    ;;
  "pr view 101 "*)
    cat <<'JSON'
{"number":101,"title":"Recovered","body":"","state":"OPEN","isDraft":false,"author":{"login":"me"},"url":"https://github.com/o/r/pull/101","headRefName":"feat/101","headRefOid":"1111111111111111111111111111111111111111","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-04T10:05:00Z","updatedAt":"2026-12-04T10:05:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"MERGEABLE","reviewDecision":null,"statusCheckRollup":[],"labels":[]}
JSON
    ;;
  "pr view 102 "*)
    cat <<'JSON'
{"number":102,"title":"Viewer recovered","body":"","state":"OPEN","isDraft":false,"author":{"login":"me"},"url":"https://github.com/o/r/pull/102","headRefName":"feat/102","headRefOid":"2222222222222222222222222222222222222222","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-04T10:05:00Z","updatedAt":"2026-12-04T10:05:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"MERGEABLE","reviewDecision":null,"statusCheckRollup":[],"labels":[]}
JSON
    ;;
  "api graphql "*)
    printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]},"comments":{"nodes":[]},"reviews":{"nodes":[]}}}}}\n'
    ;;
  *)
    exit 1
    ;;
esac
"#,
        );

        // F16: Both a failed first poll (detail = None) and a poll that lacked
        // `pr_viewer` retry after the backoff interval and apply defaults.
        let past_backoff =
            std::time::Instant::now() - super::UNREADABLE_EVERY - std::time::Duration::from_secs(5);
        view.update(cx, |app, cx| {
            app.session_panel_visible = false;
            app.core.update(cx, |core, cx| {
                core.config.gh_path = Some(gh.to_string_lossy().into_owned());
                core.config.pr_defaults = Some(PrDefaultsConfig {
                    auto_fix: Some(true),
                    merge_when_ready: None,
                    auto_archive: None,
                    since: Some("2026-12-04T10:00:00.000Z".into()),
                });
                let repo_id = core.repos[0].id.clone();
                let repo_path = core.repos[0].path.clone();
                core.worktrees.entry(repo_id).or_default().push(Worktree {
                    id: "retry-wt".into(),
                    name: "retry-wt".into(),
                    path: bg_wt.clone(),
                    repo_path,
                    title: None,
                });
                core.remember_pr(
                    &bg_wt,
                    OpenPrState { bookmark_name: None, pr_url: pr_failed.into(), linked: true },
                    cx,
                );
                core.panel_prs.insert(bg_wt.clone(), vec![pr_no_viewer.into()]);
                // Simulate failed first poll for #101 and missing-viewer first poll for #102.
                core.pr_statuses.insert(pr_failed.into(), (past_backoff, None));
                core.pr_work.unreadable.insert(pr_failed.into());
                core.pr_statuses.insert(
                    pr_no_viewer.into(),
                    (past_backoff, Some(pr(102, "me", "2026-12-04T10:05:00Z"))),
                );
                core.pr_viewer = None;
            });
        });
        core.update(cx, |core, cx| core.poll_prs(cx));

        eventually(cx, "both failed and missing-viewer background PRs retried and watched", |cx| {
            core.read_with(cx, |core, _| {
                core.pr_watch.get(pr_failed).auto_fix && core.pr_watch.get(pr_no_viewer).auto_fix
            })
        });

        // F14/F17: An inactive session whose transcript is missing on the first
        // scan is NOT marked complete; once the file appears, a later scan
        // discovers its PR and marks it complete.
        let inactive_wt = scratch._dir.path().join("inactive-wt").to_string_lossy().into_owned();
        let inactive_session = "aaaaaaaa-bbbb-cccc-dddd-000000000103";
        let pr_late = "https://github.com/o/r/pull/103";
        let claude = scratch._dir.path().join("claude-ask");
        let project_dir = claude.join("projects").join(claude_project_dir_name(&inactive_wt));
        let pi_dir = scratch._dir.path().join("pi-ask");
        std::fs::create_dir_all(&pi_dir).unwrap();
        let pi_file = pi_dir.join("pi-mention.jsonl");
        std::fs::write(
            &pi_file,
            format!(
                "{}\n{}\n",
                serde_json::json!({"type": "session", "cwd": inactive_wt}),
                serde_json::json!({
                    "type": "message",
                    "timestamp": "t",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "See https://github.com/o/r/pull/104"}]
                    }
                }),
            ),
        )
        .unwrap();

        core.update(cx, |core, _| {
            let service = Service::new(
                claude.clone(),
                scratch._dir.path().join("codex-ask"),
                scratch._dir.path().join("brain-ask"),
            );
            core.insights_service = Arc::new(parking_lot::Mutex::new(service));
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            core.worktrees.entry(repo_id).or_default().push(Worktree {
                id: "inactive-wt".into(),
                name: "inactive-wt".into(),
                path: inactive_wt.clone(),
                repo_path,
                title: None,
            });
            let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
            tab.session_id = Some(inactive_session.into());
            core.session
                .as_mut()
                .unwrap()
                .save_pane_state(&inactive_wt, PaneNode::Leaf(Pane::new(Some(tab))).to_state());
            // F15: Live Pi agent mentioning PR #104 must NOT be claimed by background transcript scan.
            core.hosted.insert(
                "pi-live-1".into(),
                crate::app_view::agents::Hosted {
                    address: "t-pi".into(),
                    worktree: inactive_wt.clone(),
                    kind: "pi".into(),
                    pid: None,
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 1,
                    seen_turn: 0,
                    session: Some(pi_file.to_string_lossy().into_owned()),
                    instance: None,
                    created_ms: 100,
                    notify_on_complete: true,
                },
            );
        });

        // First scan: Claude transcript does not exist yet -> must NOT be marked scanned.
        core.update(cx, |core, cx| core.discover_session_prs(cx));
        eventually(cx, "first transcript scan finished", |cx| {
            core.read_with(cx, |core, _| !core.pr_work.scanning_transcripts)
        });
        core.read_with(cx, |core, _| {
            assert!(
                !core.pr_work.scanned_inactive_sessions.contains(&(
                    inactive_wt.clone(),
                    InsightsAgentKind::Claude,
                    inactive_session.into(),
                )),
                "missing inactive transcript must not be marked scanned"
            );
            // F15 assertion: Pi assistant mention was NOT discovered into panel_prs.
            assert!(
                !core
                    .panel_prs
                    .get(&inactive_wt)
                    .is_some_and(|urls| urls.contains(&"https://github.com/o/r/pull/104".into())),
                "Pi assistant text mention must not be claimed by background transcript discovery"
            );
        });

        // Now write the Claude transcript (and clear MISS_TIME cache with a fresh Service)
        // and scan again -> must discover PR #103 and mark the inactive session complete.
        std::fs::create_dir_all(&project_dir).unwrap();
        let t_call = serde_json::json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "gh pr create"}}]
            }
        });
        let t_res = serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "t1", "content": format!("{pr_late}\n")}]
            }
        });
        std::fs::write(
            project_dir.join(format!("{inactive_session}.jsonl")),
            format!("{t_call}\n{t_res}\n"),
        )
        .unwrap();
        core.update(cx, |core, cx| {
            core.insights_service = Arc::new(parking_lot::Mutex::new(Service::new(
                claude.clone(),
                scratch._dir.path().join("codex-ask"),
                scratch._dir.path().join("brain-ask"),
            )));
            core.discover_session_prs(cx);
        });
        eventually(cx, "late inactive transcript discovered and marked complete", |cx| {
            core.read_with(cx, |core, _| {
                !core.pr_work.scanning_transcripts
                    && core
                        .panel_prs
                        .get(&inactive_wt)
                        .is_some_and(|urls| urls.contains(&pr_late.into()))
                    && core.pr_work.scanned_inactive_sessions.contains(&(
                        inactive_wt.clone(),
                        InsightsAgentKind::Claude,
                        inactive_session.into(),
                    ))
            })
        });

        // F18: visible_panel_prs uses the active SessionPanel's own listed PRs
        // so PRs from another agent tab in `panel_prs` cannot push visible PRs
        // past `PRS_SHOWN`.
        let active_session = "aaaaaaaa-bbbb-cccc-dddd-000000000105";
        let active_pr = "https://github.com/o/r/pull/105";
        let active_project =
            claude.join("projects").join(claude_project_dir_name(&scratch.worktree));
        std::fs::create_dir_all(&active_project).unwrap();
        let active_res = serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "t1", "content": format!("{active_pr}\n")}]
            }
        });
        std::fs::write(
            active_project.join(format!("{active_session}.jsonl")),
            format!("{t_call}\n{active_res}\n"),
        )
        .unwrap();

        view.update_in(cx, |app, window, cx| {
            app.session_panel_visible = true;
            app.core.update(cx, |core, _| {
                // Five PRs from another agent tab sit at the front of `panel_prs`.
                core.panel_prs.insert(
                    scratch.worktree.clone(),
                    (201..=205).map(|n| format!("https://github.com/o/r/pull/{n}")).collect(),
                );
                if let Some(tree) = core.trees.get(&scratch.worktree).cloned()
                    && let Some(pane_id) = tree.all_panes().first().map(|p| p.id.clone())
                {
                    let mut tab = PaneTab::new(PaneTabKind::Claude, "Claude");
                    tab.session_id = Some(active_session.into());
                    let tab_id = tab.id.clone();
                    let updated = tree.updating_pane(&pane_id, &|pane| {
                        let mut pane = pane.clone();
                        pane.tabs.push(tab.clone());
                        pane.selected_tab_id = Some(tab_id.clone());
                        pane
                    });
                    core.trees.insert(scratch.worktree.clone(), updated);
                }
            });
            app.sync_session_panel(window, cx);
        });

        eventually(cx, "active SessionPanel loaded its own PR", |cx| {
            view.read_with(cx, |app, cx| {
                app.session_panel.as_ref().is_some_and(|panel| {
                    panel
                        .read(cx)
                        .listed_pr_urls_for(&scratch.worktree)
                        .is_some_and(|urls| urls.contains(&active_pr.into()))
                })
            })
        });

        let (shown, _) = core.read_with(cx, |core, cx| core.visible_panel_prs(cx));
        assert!(
            shown.contains(&active_pr.into()),
            "active SessionPanel PR must stay in `shown`: {shown:?}"
        );
        assert!(
            !shown.contains(&"https://github.com/o/r/pull/201".into()),
            "other tab's hidden PRs must not crowd `shown`: {shown:?}"
        );
    }

    #[gpui_kit::test]
    fn discover_branch_prs_tracks_multiple_open_prs_and_clears_when_closed(
        cx: &mut TestAppContext,
    ) {
        use super::super::test_support::git;
        use tempest_core::worktree::Worktree;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        git(&scratch.repo, &["remote", "add", "origin", "https://github.com/acme/demo.git"]);
        let wt_dir = scratch._dir.path().canonicalize().unwrap().join("feature-multi-pr");
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "feat/multi", &wt_dir.to_string_lossy()],
        );
        let bg_worktree = wt_dir.canonicalize().unwrap().to_string_lossy().into_owned();

        let state_file = scratch.config.join("gh-list-state.json");
        std::fs::write(
            &state_file,
            r#"[
  {"number": 201, "url": "https://github.com/acme/demo/pull/201", "title": "To main", "state": "OPEN", "isDraft": false, "headRefName": "feat/multi", "isCrossRepository": false},
  {"number": 202, "url": "https://github.com/acme/demo/pull/202", "title": "To release", "state": "OPEN", "isDraft": true, "headRefName": "feat/multi", "isCrossRepository": false}
]"#,
        )
        .unwrap();

        let gh = scratch.config.join("fake-gh-multi-branch");
        write_executable(
            &gh,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "pr list --repo acme/demo "*)
    cat '{}'
    ;;
  "pr list --repo me/demo "*)
    printf '[]\n'
    ;;
  "pr view "*)
    exit 1
    ;;
  *)
    exit 1
    ;;
esac
"#,
                state_file.display()
            ),
        );

        core.update(cx, |core, _| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            core.worktrees.entry(repo_id).or_default().push(Worktree {
                id: "feature-multi-pr".into(),
                name: "feature-multi-pr".into(),
                path: bg_worktree.clone(),
                repo_path,
                title: None,
            });
        });

        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "multiple open branch PRs discovered", |cx| {
            core.read_with(cx, |core, _| core.sidebar_open_prs(&bg_worktree).len() == 2)
        });

        let open = core.read_with(cx, |core, _| core.sidebar_open_prs(&bg_worktree));
        assert_eq!(open[0].number, 201);
        assert!(!open[0].is_draft);
        assert_eq!(open[1].number, 202);
        assert!(open[1].is_draft);

        // F9: Secondary discovered PR (#202) resolves authoritatively to `bg_worktree`
        // even when another worktree has the same branch name in `sidebar_info`.
        let secondary_detail = review::parse_detail(
            &serde_json::json!({
                "number": 202,
                "title": "To release",
                "state": "OPEN",
                "isDraft": true,
                "url": "https://github.com/acme/demo/pull/202",
                "headRefName": "feat/multi",
                "baseRefName": "release",
                "isCrossRepository": false,
            })
            .to_string(),
            "acme",
            "demo",
        )
        .unwrap();
        core.update(cx, |core, _| {
            core.sidebar_info.entry(scratch.worktree.clone()).or_default().bookmark_name =
                Some("feat/multi".into());
            assert_eq!(
                core.pr_worktree_path_for_detail(
                    "https://github.com/acme/demo/pull/202",
                    Some(&secondary_detail),
                )
                .as_deref(),
                Some(bg_worktree.as_str())
            );
        });

        // Pushed to a fork, the branch is not the one of that name in `origin`.
        git(&scratch.repo, &["remote", "add", "fork", "https://github.com/me/demo.git"]);
        for (remote, count) in [("fork", 0), ("origin", 2)] {
            git(&scratch.repo, &["config", "branch.feat/multi.pushRemote", remote]);
            core.update(cx, |core, cx| core.discover_branch_prs(cx));
            eventually(cx, "the branch's pull requests are those of its repository", |cx| {
                core.read_with(cx, |core, _| core.sidebar_open_prs(&bg_worktree).len() == count)
            });
        }

        // Once GitHub no longer returns open PRs for the branch, the next scan clears them.
        std::fs::write(&state_file, "[]").unwrap();
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "closed branch PRs cleared from sidebar", |cx| {
            core.read_with(cx, |core, _| core.sidebar_open_prs(&bg_worktree).is_empty())
        });
    }

    #[gpui_kit::test]
    fn discover_branch_prs_scans_fork_once_per_repo_and_matches_fork_to_origin_prs(
        cx: &mut TestAppContext,
    ) {
        use super::super::test_support::git;
        use tempest_core::worktree::Worktree;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let root = scratch._dir.path().canonicalize().unwrap();
        git(&scratch.repo, &["remote", "add", "origin", "https://github.com/Acme/Demo.git"]);
        git(&scratch.repo, &["remote", "add", "fork", "https://github.com/Me/Demo.git"]);

        let add_wt = |dir_name: &str, branch: &str, push_remote: &str| {
            let wt_dir = root.join(dir_name);
            git(&scratch.repo, &["worktree", "add", "-q", "-b", branch, &wt_dir.to_string_lossy()]);
            git(&scratch.repo, &["config", &format!("branch.{branch}.pushRemote"), push_remote]);
            wt_dir.canonicalize().unwrap().to_string_lossy().into_owned()
        };

        let wt_in_fork = add_wt("wt-in-fork", "feat/in-fork", "fork");
        let wt_to_origin = add_wt("wt-to-origin", "feat/to-origin", "fork");
        let wt_both = add_wt("wt-both", "feat/both", "fork");
        let wt_on_origin = add_wt("wt-on-origin", "feat/on-origin", "origin");

        let origin_file = scratch.config.join("gh-origin-fork-test.json");
        let fork_file = scratch.config.join("gh-fork-fork-test.json");
        let gh_log = scratch.config.join("gh-fork-test.log");
        let view_state = scratch.config.join("gh-view-state.txt");
        let fail_repo = scratch.config.join("gh-fail-repo.txt");
        std::fs::write(&view_state, "OPEN").unwrap();
        std::fs::write(&fail_repo, "").unwrap();

        std::fs::write(
            &origin_file,
            r#"[
  {"number": 10, "url": "https://github.com/acme/demo/pull/10", "title": "Origin same-name", "state": "OPEN", "isDraft": false, "headRefName": "feat/in-fork", "headRepositoryOwner": {"login": "acme"}, "isCrossRepository": false},
  {"number": 11, "url": "https://github.com/acme/demo/pull/11", "title": "Alice fork PR", "state": "OPEN", "isDraft": false, "headRefName": "feat/in-fork", "headRepositoryOwner": {"login": "alice"}, "isCrossRepository": true},
  {"number": 12, "url": "https://github.com/acme/demo/pull/12", "title": "My fork to origin", "state": "OPEN", "isDraft": false, "headRefName": "feat/to-origin", "headRepositoryOwner": {"login": "Me"}, "isCrossRepository": true},
  {"number": 13, "url": "https://github.com/acme/demo/pull/13", "title": "Origin branch PR", "state": "OPEN", "isDraft": false, "headRefName": "feat/on-origin", "headRepositoryOwner": {"login": "acme"}, "isCrossRepository": false},
  {"number": 14, "url": "https://github.com/acme/demo/pull/14", "title": "Both: into origin", "state": "OPEN", "isDraft": false, "headRefName": "feat/both", "headRepositoryOwner": {"login": "me"}, "isCrossRepository": true},
  {"number": 15, "url": "https://github.com/acme/demo/pull/15", "title": "My fork PR on origin branch name", "state": "OPEN", "isDraft": false, "headRefName": "feat/on-origin", "headRepositoryOwner": {"login": "me"}, "isCrossRepository": true}
]"#,
        )
        .unwrap();
        std::fs::write(
            &fork_file,
            r#"[
  {"number": 101, "url": "https://github.com/me/demo/pull/101", "title": "In fork PR", "state": "OPEN", "isDraft": true, "headRefName": "feat/in-fork", "headRepositoryOwner": {"login": "me"}, "isCrossRepository": false},
  {"number": 102, "url": "https://github.com/me/demo/pull/102", "title": "Both: in fork", "state": "OPEN", "isDraft": false, "headRefName": "feat/both", "headRepositoryOwner": {"login": "me"}, "isCrossRepository": false},
  {"number": 103, "url": "https://github.com/me/demo/pull/103", "title": "Fork same-name for origin branch", "state": "OPEN", "isDraft": false, "headRefName": "feat/on-origin", "headRepositoryOwner": {"login": "me"}, "isCrossRepository": false},
  {"number": 104, "url": "https://github.com/me/demo/pull/104", "title": "Bob PR into my fork", "state": "OPEN", "isDraft": false, "headRefName": "feat/in-fork", "headRepositoryOwner": {"login": "bob"}, "isCrossRepository": true}
]"#,
        )
        .unwrap();

        let gh = scratch.config.join("fake-gh-fork-scan");
        write_executable(
            &gh,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
fail=$(cat '{}')
case "$*" in
  "pr list --repo Acme/Demo "*|"pr list --repo acme/demo "*)
    [ "$fail" = "origin" ] && exit 1
    cat '{}'
    ;;
  "pr list --repo Me/Demo "*|"pr list --repo me/demo "*)
    [ "$fail" = "fork" ] && exit 1
    cat '{}'
    ;;
  "pr view 12 --repo acme/demo "*)
    state=$(cat '{}')
    printf '{{"number":12,"title":"My fork to origin","body":"","state":"%s","isDraft":false,"author":{{"login":"me"}},"url":"https://github.com/acme/demo/pull/12","headRefName":"feat/to-origin","headRepositoryOwner":{{"login":"Me"}},"headRefOid":"1212121212121212121212121212121212121212","baseRefName":"main","isCrossRepository":true,"createdAt":"2026-12-04T10:05:00Z","updatedAt":"2026-12-04T10:05:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"MERGEABLE","reviewDecision":null,"statusCheckRollup":[],"labels":[]}}\n' "$state"
    ;;
  "pr view 101 --repo me/demo "*)
    state=$(cat '{}')
    printf '{{"number":101,"title":"In fork PR","body":"","state":"%s","isDraft":true,"author":{{"login":"me"}},"url":"https://github.com/me/demo/pull/101","headRefName":"feat/in-fork","headRepositoryOwner":{{"login":"me"}},"headRefOid":"1010101010101010101010101010101010101010","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-04T10:05:00Z","updatedAt":"2026-12-04T10:05:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"MERGEABLE","reviewDecision":null,"statusCheckRollup":[],"labels":[]}}\n' "$state"
    ;;
  "api graphql "*)
    printf '{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"nodes":[]}},"comments":{{"nodes":[]}},"reviews":{{"nodes":[]}}}}}}}}}}\n'
    ;;
  *)
    exit 1
    ;;
esac
"#,
                gh_log.display(),
                fail_repo.display(),
                origin_file.display(),
                fork_file.display(),
                view_state.display(),
                view_state.display(),
            ),
        );

        core.update(cx, |core, _| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            let list = core.worktrees.entry(repo_id).or_default();
            for (id, path) in [
                ("wt-in-fork", &wt_in_fork),
                ("wt-to-origin", &wt_to_origin),
                ("wt-both", &wt_both),
                ("wt-on-origin", &wt_on_origin),
            ] {
                list.push(Worktree {
                    id: id.into(),
                    name: id.into(),
                    path: path.clone(),
                    repo_path: repo_path.clone(),
                    title: None,
                });
            }
        });

        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "fork and cross-repo PRs discovered across all worktrees", |cx| {
            core.read_with(cx, |core, _| {
                core.pr_work.scanning_branches == 0
                    && core.sidebar_open_prs(&wt_in_fork).len() == 1
                    && core.sidebar_open_prs(&wt_to_origin).len() == 1
                    && core.sidebar_open_prs(&wt_both).len() == 2
                    && core.sidebar_open_prs(&wt_on_origin).len() == 1
            })
        });

        core.read_with(cx, |core, _| {
            let in_fork = core.sidebar_open_prs(&wt_in_fork);
            assert_eq!(in_fork[0].url, "https://github.com/me/demo/pull/101");
            assert!(in_fork[0].is_draft);

            let to_origin = core.sidebar_open_prs(&wt_to_origin);
            assert_eq!(to_origin[0].url, "https://github.com/acme/demo/pull/12");

            let both = core.sidebar_open_prs(&wt_both);
            assert_eq!(both[0].url, "https://github.com/acme/demo/pull/14");
            assert_eq!(both[1].url, "https://github.com/me/demo/pull/102");

            let on_origin = core.sidebar_open_prs(&wt_on_origin);
            assert_eq!(on_origin[0].url, "https://github.com/acme/demo/pull/13");
        });

        // Each repository (`origin` and `fork`) must be queried once per scan,
        // even though three worktrees push to `fork`.
        let log = std::fs::read_to_string(&gh_log).unwrap();
        let origin_lists =
            log.lines().filter(|line| line.starts_with("pr list --repo Acme/Demo ")).count();
        let fork_lists =
            log.lines().filter(|line| line.starts_with("pr list --repo me/demo ")).count();
        assert_eq!(origin_lists, 1, "origin should be listed once per scan: {log}");
        assert_eq!(fork_lists, 1, "fork should be listed once per scan: {log}");

        // A partial scan failure (origin fails while fork succeeds, or fork fails
        // while origin succeeds) must preserve the previously cached PR list.
        for failed in ["origin", "fork"] {
            std::fs::write(&fail_repo, failed).unwrap();
            core.update(cx, |core, cx| core.discover_branch_prs(cx));
            eventually(cx, "partial scan finished", |cx| {
                core.read_with(cx, |core, _| core.pr_work.scanning_branches == 0)
            });
            core.read_with(cx, |core, _| {
                let both = core.sidebar_open_prs(&wt_both);
                assert_eq!(both.len(), 2, "partial failure ({failed}) must not drop PRs: {both:?}");
                assert_eq!(both[0].url, "https://github.com/acme/demo/pull/14");
                assert_eq!(both[1].url, "https://github.com/me/demo/pull/102");
                assert_eq!(
                    core.worktree_pr_state(&wt_both).map(|s| s.pr_url.as_str()),
                    Some("https://github.com/acme/demo/pull/14"),
                    "partial failure ({failed}) must not overwrite primary PR"
                );
            });
        }
        // A partial scan failure on an ordinary branch named `tempest/pr-10`
        // must not fall through to the review-checkout fallback and attach
        // unrelated origin PR #10.
        let wt_pr_named = add_wt("wt-pr-named", "tempest/pr-10", "fork");
        core.update(cx, |core, _| {
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            core.worktrees.entry(repo_id).or_default().push(Worktree {
                id: "wt-pr-named".into(),
                name: "wt-pr-named".into(),
                path: wt_pr_named.clone(),
                repo_path,
                title: None,
            });
        });
        std::fs::write(&fail_repo, "fork").unwrap();
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "incomplete scan for tempest/pr-10 finished", |cx| {
            core.read_with(cx, |core, _| core.pr_work.scanning_branches == 0)
        });
        core.read_with(cx, |core, _| {
            assert!(
                core.sidebar_open_prs(&wt_pr_named).is_empty(),
                "incomplete scan must not misclassify tempest/pr-10 as unrelated origin #10"
            );
        });
        std::fs::write(&fail_repo, "").unwrap();

        // Wait until initial polls populate `pr_statuses` for both #12 and #101,
        // then close them on GitHub and verify the next scan clears both promptly.
        eventually(cx, "initial status polls populated for fork and cross-repo PRs", |cx| {
            core.read_with(cx, |core, _| {
                core.pr_statuses.contains_key("https://github.com/acme/demo/pull/12")
                    && core.pr_statuses.contains_key("https://github.com/me/demo/pull/101")
                    && !core.pr_work.is_polling("https://github.com/acme/demo/pull/12")
                    && !core.pr_work.is_polling("https://github.com/me/demo/pull/101")
            })
        });

        std::fs::write(&view_state, "MERGED").unwrap();
        std::fs::write(&origin_file, "[]").unwrap();
        std::fs::write(&fork_file, "[]").unwrap();
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "merged fork and cross-repo PRs cleared from sidebar", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_open_prs(&wt_in_fork).is_empty()
                    && core.sidebar_open_prs(&wt_to_origin).is_empty()
                    && core.sidebar_open_prs(&wt_both).is_empty()
                    && core.sidebar_open_prs(&wt_on_origin).is_empty()
            })
        });

        // Even when `origin` is not a GitHub remote, a branch pushed to a GitHub
        // fork still discovers its PR in that fork.
        git(
            &scratch.repo,
            &["remote", "set-url", "origin", "https://git.example.com/acme/demo.git"],
        );
        std::fs::write(
            &fork_file,
            r#"[{"number": 105, "url": "https://github.com/me/demo/pull/105", "title": "Non-GH origin fork PR", "state": "OPEN", "isDraft": false, "headRefName": "feat/in-fork", "headRepositoryOwner": {"login": "me"}, "isCrossRepository": false}]"#,
        )
        .unwrap();
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "fork PR discovered even when origin is not on GitHub", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_open_prs(&wt_in_fork)
                    .first()
                    .is_some_and(|p| p.url == "https://github.com/me/demo/pull/105")
            })
        });

        // F7/F13: On a first scan where `origin` fails (inaccessible) and `fork`
        // succeeds, the newly discovered fork PR is still surfaced immediately.
        git(&scratch.repo, &["remote", "set-url", "origin", "https://github.com/Acme/Demo.git"]);
        let wt_first_fail = add_wt("wt-first-fail", "feat/first-fail", "fork");
        core.update(cx, |core, _| {
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            core.worktrees.entry(repo_id).or_default().push(Worktree {
                id: "wt-first-fail".into(),
                name: "wt-first-fail".into(),
                path: wt_first_fail.clone(),
                repo_path,
                title: None,
            });
        });
        std::fs::write(&fail_repo, "origin").unwrap();
        std::fs::write(
            &fork_file,
            r#"[
  {"number": 106, "url": "https://github.com/me/demo/pull/106", "title": "First scan fork PR", "state": "OPEN", "isDraft": false, "headRefName": "feat/first-fail", "headRepositoryOwner": {"login": "me"}, "isCrossRepository": false},
  {"number": 107, "url": "https://user:secret-token@github.com/me/demo/pull/107", "title": "Credential URL", "state": "OPEN", "isDraft": false, "headRefName": "feat/in-fork", "headRepositoryOwner": {"login": "me"}, "isCrossRepository": false}
]"#,
        )
        .unwrap();
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "first scan fork PR shown despite failing origin", |cx| {
            core.read_with(cx, |core, _| {
                core.pr_work.scanning_branches == 0
                    && core
                        .sidebar_open_prs(&wt_first_fail)
                        .first()
                        .is_some_and(|p| p.url == "https://github.com/me/demo/pull/106")
            })
        });
        // F6: Credential-bearing PR URL must never be saved into session or discovered state.
        core.read_with(cx, |core, _| {
            assert!(
                core.worktree_pr_state(&wt_in_fork)
                    .is_none_or(|s| !s.pr_url.contains("secret-token")),
                "credential-bearing URL must not be remembered"
            );
            assert!(
                core.discovered_branch_prs
                    .get(&wt_in_fork)
                    .is_none_or(|d| d.prs.iter().all(|p| !p.url.contains("secret-token"))),
                "credential-bearing URL must not be cached"
            );
        });
        std::fs::write(&fail_repo, "").unwrap();

        // F11/F14: Switching a worktree from a branch with a remembered unlinked
        // fork-to-origin PR to another branch (or detached HEAD) hides that PR.
        core.update(cx, |core, cx| {
            let mut detail = review::parse_detail(
                &serde_json::json!({
                    "number": 12,
                    "title": "My fork to origin",
                    "state": "OPEN",
                    "isDraft": false,
                    "url": "https://github.com/acme/demo/pull/12",
                    "headRefName": "feat/to-origin",
                    "headRepositoryOwner": {"login": "Me"},
                    "baseRefName": "main",
                    "isCrossRepository": true,
                })
                .to_string(),
                "acme",
                "demo",
            )
            .unwrap();
            detail.is_cross_repository = true;
            core.pr_statuses.insert(
                "https://github.com/acme/demo/pull/12".into(),
                (std::time::Instant::now(), Some(detail)),
            );
            core.discovered_branch_prs.remove(&wt_to_origin);
            core.remember_pr(
                &wt_to_origin,
                tempest_core::session_state::OpenPrState {
                    bookmark_name: None,
                    pr_url: "https://github.com/acme/demo/pull/12".into(),
                    linked: false,
                },
                cx,
            );
            core.sidebar_info.entry(wt_to_origin.clone()).or_default().bookmark_name =
                Some("feat/other".into());
        });
        assert!(
            core.read_with(cx, |core, _| core.sidebar_open_prs(&wt_to_origin).is_empty()),
            "switching branch must hide unlinked remembered fork-to-origin PR"
        );

        // F10: Even without a repository snapshot (e.g. truncated origin), an
        // empty scan that checked `acme/demo` re-polls an open remembered
        // fork-to-origin PR for that branch.
        core.update(cx, |core, cx| {
            core.sidebar_info.entry(wt_to_origin.clone()).or_default().bookmark_name =
                Some("feat/to-origin".into());
            core.apply_discovered_branch_prs(
                vec![super::DiscoveredBranchWorktree {
                    worktree_path: wt_to_origin.clone(),
                    vcs: tempest_core::types::VcsType::Git,
                    head: Some("feat/to-origin".into()),
                    pushed_head: Some("feat/to-origin".into()),
                    expected_push_target: None,
                    prs: Vec::new(),
                    is_review_checkout: false,
                    partial: false,
                    checked_repos: vec!["acme/demo".into(), "me/demo".into()],
                    jj_review_head_oid: None,
                }],
                Vec::new(),
                cx,
            );
            assert!(
                core.pr_work.is_polling("https://github.com/acme/demo/pull/12"),
                "empty scan of checked truncated origin must re-poll open fork-to-origin PR"
            );
        });
    }

    #[gpui_kit::test]
    fn a_branch_pushed_under_another_name_matches_its_pushed_pr_not_local_name(
        cx: &mut TestAppContext,
    ) {
        use super::super::test_support::git;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        git(&scratch.repo, &["remote", "add", "origin", "https://github.com/acme/demo.git"]);
        git(&scratch.repo, &["checkout", "-q", "-b", "topic"]);
        let topic_wt = scratch.worktree.clone();
        git(
            &scratch.repo,
            &["config", "remote.origin.push", "refs/heads/topic:refs/heads/alice-topic"],
        );

        let gh = scratch.config.join("fake-gh-renamed-branch");
        write_executable(
            &gh,
            r#"#!/bin/sh
case "$*" in
  "pr list "*)
    cat <<'JSON'
[
  {"number": 301, "url": "https://github.com/acme/demo/pull/301", "title": "Someone else's topic", "state": "OPEN", "isDraft": false, "headRefName": "topic", "isCrossRepository": false},
  {"number": 302, "url": "https://github.com/acme/demo/pull/302", "title": "Alice's pushed topic", "state": "OPEN", "isDraft": false, "headRefName": "alice-topic", "isCrossRepository": false}
]
JSON
    ;;
  *)
    exit 1
    ;;
esac
"#,
        );

        core.update(cx, |core, _| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
        });
        let applied = core.update(cx, |core, cx| {
            core.refresh_sidebar_info(cx);
            core.sidebar_info_gen
        });
        eventually(cx, "sidebar info refreshed for renamed branch", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_info_applied_gen >= applied
                    && core
                        .sidebar_info
                        .get(&topic_wt)
                        .and_then(|info| info.bookmark_name.as_deref())
                        == Some("topic")
            })
        });

        // 1. `discover_branch_prs` picks #302 (`alice-topic`), not #301 (`topic`).
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "pushed-name branch PR discovered", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_open_prs(&topic_wt).iter().any(|pr| pr.number == 302)
            })
        });
        let open = core.read_with(cx, |core, _| core.sidebar_open_prs(&topic_wt));
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].number, 302);

        // 2. `pr_worktree_path_for_detail` matches `alice-topic` and rejects `topic`
        //    even without discovered/remembered PRs; `sidebar_open_prs` also keeps
        //    a remembered `alice-topic` PR visible while filtering out `topic`.
        core.update(cx, |core, cx| {
            use tempest_core::session_state::OpenPrState;

            core.discovered_branch_prs.remove(&topic_wt);
            core.discovered_pr_states.remove(&topic_wt);
            if let Some(session) = &mut core.session {
                session.save_pr_state(&topic_wt, None);
            }
            let mut theirs = pr(301, "bob", "2026-12-04T10:05:00Z");
            (theirs.owner, theirs.repo) = ("acme".into(), "demo".into());
            theirs.head_ref_name = "topic".into();
            let mut ours = pr(302, "alice", "2026-12-04T10:05:00Z");
            (ours.owner, ours.repo) = ("acme".into(), "demo".into());
            ours.head_ref_name = "alice-topic".into();
            assert_eq!(
                core.pr_worktree_path_for_detail(
                    "https://github.com/acme/demo/pull/301",
                    Some(&theirs),
                ),
                None
            );
            assert_eq!(
                core.pr_worktree_path_for_detail(
                    "https://github.com/acme/demo/pull/302",
                    Some(&ours),
                )
                .as_deref(),
                Some(topic_wt.as_str())
            );
            let ours_url = "https://github.com/acme/demo/pull/302".to_owned();
            core.pr_statuses.insert(ours_url.clone(), (std::time::Instant::now(), Some(ours)));
            core.remember_pr(
                &topic_wt,
                OpenPrState { bookmark_name: None, pr_url: ours_url, linked: false },
                cx,
            );
            let shown = core.sidebar_open_prs(&topic_wt);
            assert_eq!(shown.len(), 1);
            assert_eq!(shown[0].number, 302);
        });

        // 3. `let_go_of_others_prs` drops a mistakenly remembered `topic` PR on
        //    this worktree while keeping `alice-topic`.
        core.update(cx, |core, cx| {
            use tempest_core::session_state::OpenPrState;

            let theirs_url = "https://github.com/acme/demo/pull/301".to_owned();
            let mut theirs = pr(301, "bob", "2026-12-04T10:05:00Z");
            (theirs.owner, theirs.repo) = ("acme".into(), "demo".into());
            theirs.head_ref_name = "topic".into();
            core.pr_statuses.insert(theirs_url.clone(), (std::time::Instant::now(), Some(theirs)));
            core.pr_work.transcripts_behind = Some(Default::default());
            core.remember_pr(
                &topic_wt,
                OpenPrState { bookmark_name: None, pr_url: theirs_url.clone(), linked: false },
                cx,
            );
            core.let_go_of_others_prs(cx);
            assert!(core.worktree_pr_state(&topic_wt).is_none());
        });

        // 3b. Remapping the same local branch from `alice-topic` to `bob-topic` (which has
        //     no open PR) drops the previously remembered `alice-topic` PR and unbinds its watch.
        core.update(cx, |core, cx| {
            use tempest_core::session_state::OpenPrState;

            let ours_url = "https://github.com/acme/demo/pull/302".to_owned();
            core.pr_work.transcripts_behind = Some(Default::default());
            core.remember_pr(
                &topic_wt,
                OpenPrState { bookmark_name: None, pr_url: ours_url.clone(), linked: false },
                cx,
            );
            let watch = core.pr_watch.entry(&ours_url);
            watch.auto_fix = true;
            watch.agent_id = Some("t-1".into());
            watch.worktree_path = Some(topic_wt.clone());
        });
        git(
            &scratch.repo,
            &["config", "remote.origin.push", "refs/heads/topic:refs/heads/bob-topic"],
        );
        let remapped = core.update(cx, |core, cx| {
            core.refresh_sidebar_info(cx);
            core.sidebar_info_gen
        });
        eventually(cx, "remapped push target clears old alice-topic PR and watch", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_info_applied_gen >= remapped
                    && core.worktree_pr_state(&topic_wt).is_none()
                    && core
                        .pr_watch
                        .get("https://github.com/acme/demo/pull/302")
                        .worktree_path
                        .is_none()
            })
        });

        // 3c. Temporarily switching to another local branch (`main`) does NOT erase
        //     watch settings on the original branch's remembered PR.
        core.update(cx, |core, cx| {
            use tempest_core::session_state::OpenPrState;

            let ours_url = "https://github.com/acme/demo/pull/302".to_owned();
            core.remember_pr(
                &topic_wt,
                OpenPrState { bookmark_name: None, pr_url: ours_url.clone(), linked: false },
                cx,
            );
            let watch = core.pr_watch.entry(&ours_url);
            watch.auto_fix = true;
            watch.agent_id = Some("t-2".into());
            watch.worktree_path = Some(topic_wt.clone());
        });
        git(&scratch.repo, &["checkout", "-q", "main"]);
        let switched = core.update(cx, |core, cx| {
            core.refresh_sidebar_info(cx);
            core.sidebar_info_gen
        });
        eventually(cx, "switching to main preserves watch on original PR", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_info_applied_gen >= switched
                    && core
                        .sidebar_info
                        .get(&topic_wt)
                        .and_then(|info| info.bookmark_name.as_deref())
                        == Some("main")
            })
        });
        core.read_with(cx, |core, _| {
            let watch = core.pr_watch.get("https://github.com/acme/demo/pull/302");
            assert!(watch.auto_fix, "switching branches must not erase watch settings");
            assert_eq!(watch.worktree_path.as_deref(), Some(topic_wt.as_str()));
        });
        git(&scratch.repo, &["checkout", "-q", "topic"]);
        let back = core.update(cx, |core, cx| {
            core.refresh_sidebar_info(cx);
            core.sidebar_info_gen
        });
        eventually(cx, "switched back to topic", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_info_applied_gen >= back
                    && core
                        .sidebar_info
                        .get(&topic_wt)
                        .and_then(|info| info.bookmark_name.as_deref())
                        == Some("topic")
            })
        });

        // 4. Tracking a differently-named upstream branch with `push.default = upstream`
        //    also discovers #302 (`alice-topic`), not #301 (`topic`).
        git(&scratch.repo, &["config", "--unset-all", "remote.origin.push"]);
        git(&scratch.repo, &["config", "branch.topic.remote", "origin"]);
        git(&scratch.repo, &["config", "branch.topic.merge", "refs/heads/alice-topic"]);
        git(&scratch.repo, &["config", "push.default", "upstream"]);
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "upstream-tracked renamed branch PR discovered", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_open_prs(&topic_wt).iter().any(|pr| pr.number == 302)
            })
        });
        let open = core.read_with(cx, |core, _| core.sidebar_open_prs(&topic_wt));
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].number, 302);

        // 5. A branch that only tracks `origin/main` (trunk) still looks up its own
        //    local branch name (`topic`), not `main`, even with `push.default = upstream`.
        git(&scratch.repo, &["config", "branch.topic.merge", "refs/heads/main"]);
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "trunk-tracking branch looks up local name", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_open_prs(&topic_wt).iter().any(|pr| pr.number == 301)
            })
        });
        let open = core.read_with(cx, |core, _| core.sidebar_open_prs(&topic_wt));
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].number, 301);
    }

    #[gpui_kit::test]
    fn sidebar_open_prs_handles_branch_switch_detached_head_fork_detail_and_fresh_scans(
        cx: &mut TestAppContext,
    ) {
        use std::time::{Duration, Instant};

        use super::super::test_support::git;
        use super::BACKGROUND_OPEN_EVERY;
        use tempest_core::pr::detail::{CommentCounts, transform};
        use tempest_core::session_state::OpenPrState;
        use tempest_core::worktree::Worktree;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        git(&scratch.repo, &["remote", "add", "origin", "https://github.com/acme/demo.git"]);
        let wt_dir = scratch._dir.path().canonicalize().unwrap().join("feature-fix-regressions");
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "feat/branch-a", &wt_dir.to_string_lossy()],
        );
        let wt = wt_dir.canonicalize().unwrap().to_string_lossy().into_owned();
        let pr_url = "https://github.com/acme/demo/pull/301";
        let fork_url = "https://github.com/acme/demo/pull/302";

        let list_file = scratch.config.join("gh-list-regressions.json");
        std::fs::write(
            &list_file,
            format!(
                r#"[{{"number": 301, "url": "{pr_url}", "title": "Ready now", "state": "OPEN", "isDraft": false, "headRefName": "feat/branch-a", "isCrossRepository": false}}]"#
            ),
        )
        .unwrap();

        let gh = scratch.config.join("fake-gh-regressions");
        write_executable(
            &gh,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "pr list "*)
    cat '{}'
    ;;
  "pr view "*)
    exit 1
    ;;
  *)
    exit 1
    ;;
esac
"#,
                list_file.display()
            ),
        );

        let old_draft_detail = review::parse_detail(
            &serde_json::json!({
                "number": 301,
                "title": "WIP draft",
                "state": "OPEN",
                "isDraft": true,
                "url": pr_url,
                "headRefName": "feat/branch-a",
                "baseRefName": "main",
                "isCrossRepository": false,
            })
            .to_string(),
            "acme",
            "demo",
        )
        .unwrap();
        let fork_pr_detail = transform(
            &serde_json::json!({
                "number": 302,
                "url": fork_url,
                "state": "OPEN",
                "isDraft": false,
                "title": "Fork PR",
                "headRefName": "fork-branch",
                "isCrossRepository": true,
                "createdAt": "2026-12-01T00:00:00Z",
                "mergedAt": null,
                "reviews": [],
                "statusCheckRollup": []
            }),
            CommentCounts::default(),
        );

        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            core.worktrees.entry(repo_id).or_default().push(Worktree {
                id: "feature-fix-regressions".into(),
                name: "feature-fix-regressions".into(),
                path: wt.clone(),
                repo_path,
                title: None,
            });
            // F4/F7: Older cached status says Draft + "WIP draft".
            core.pr_statuses.insert(
                pr_url.into(),
                (Instant::now() - Duration::from_secs(60), Some(old_draft_detail)),
            );
            // F1: Fork PR cached in `pr_details` on the default worktree must survive same-repo snapshots.
            core.pr_details
                .insert(scratch.worktree.clone(), (Instant::now(), Some(fork_pr_detail)));
            core.remember_pr(
                &wt,
                OpenPrState { bookmark_name: None, pr_url: pr_url.into(), linked: false },
                cx,
            );
        });

        // Scan on feat/branch-a: newer branch scan overrides stale draft title/state (F4/F7),
        // and fork pr_details on scratch.worktree is preserved (F1).
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "fresh branch scan applied", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_open_prs(&wt)
                    .first()
                    .is_some_and(|p| p.number == 301 && !p.is_draft && p.title == "Ready now")
            })
        });
        assert!(
            core.read_with(cx, |core, _| core.pr_details.contains_key(&scratch.worktree)),
            "F1: fork PR detail must not be evicted by fork-filtered repo snapshot"
        );

        // F2: Switching sidebar_info to branch B immediately hides branch A's PR (even remembered).
        core.update(cx, |core, cx| {
            core.sidebar_info.entry(wt.clone()).or_default().bookmark_name =
                Some("feat/branch-b".into());
            cx.notify();
        });
        assert!(
            core.read_with(cx, |core, _| core.sidebar_open_prs(&wt).is_empty()),
            "F2: switching branch hides previous branch's discovered and remembered PR"
        );

        // Switch back to branch A, then detach HEAD in git and run discover_branch_prs (F5).
        core.update(cx, |core, _| {
            core.sidebar_info.remove(&wt);
        });
        assert_eq!(core.read_with(cx, |core, _| core.sidebar_open_prs(&wt).len()), 1);
        git(&wt_dir, &["checkout", "-q", "--detach", "HEAD"]);
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "detached HEAD clears branch PRs", |cx| {
            core.read_with(cx, |core, _| {
                !core.discovered_branch_prs.contains_key(&wt)
                    && core.sidebar_open_prs(&wt).is_empty()
            })
        });

        // F3: An unwatched background open PR (e.g. fork PR) is re-polled once
        // `BACKGROUND_OPEN_EVERY` elapses so a merged PR does not stay open forever.
        let fork_view_gh = scratch.config.join("fake-gh-fork-merge");
        write_executable(
            &fork_view_gh,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "api user --jq .login")
    printf 'me\n'
    ;;
  "pr view "*)
    cat <<'JSON'
{{
  "number": 302,
  "title": "Fork PR",
  "body": "",
  "state": "MERGED",
  "isDraft": false,
  "author": {{"login": "someone"}},
  "url": "{fork_url}",
  "headRefName": "fork-branch",
  "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "baseRefName": "main",
  "isCrossRepository": true,
  "createdAt": "2026-12-01T00:00:00Z",
  "updatedAt": "2026-12-01T00:00:00Z",
  "additions": 1,
  "deletions": 0,
  "changedFiles": 1,
  "mergeable": "UNKNOWN",
  "reviewDecision": null,
  "statusCheckRollup": [],
  "labels": []
}}
JSON
    ;;
  *)
    exit 1
    ;;
esac
"#
            ),
        );
        let open_fork_status = review::parse_detail(
            &serde_json::json!({
                "number": 302,
                "title": "Fork PR",
                "state": "OPEN",
                "isDraft": false,
                "url": fork_url,
                "headRefName": "fork-branch",
                "baseRefName": "main",
                "isCrossRepository": true,
            })
            .to_string(),
            "acme",
            "demo",
        )
        .unwrap();
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(fork_view_gh.to_string_lossy().into_owned());
            core.remember_pr(
                &scratch.worktree,
                OpenPrState { bookmark_name: None, pr_url: fork_url.into(), linked: false },
                cx,
            );
            core.pr_statuses.insert(
                fork_url.into(),
                (
                    Instant::now() - BACKGROUND_OPEN_EVERY - Duration::from_secs(5),
                    Some(open_fork_status),
                ),
            );
            core.poll_prs(cx);
        });
        eventually(cx, "stale open fork PR re-polled to MERGED", |cx| {
            core.read_with(cx, |core, _| {
                core.pr_is_done(fork_url) && core.sidebar_open_prs(&scratch.worktree).is_empty()
            })
        });
    }

    #[gpui_kit::test]
    fn unknown_mergeability_probes_rest_retries_fast_and_autofixes_conflict(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let pr_url = "https://github.com/o/r/pull/30";
        let state_file = scratch.config.join("rest-probe-count");
        let gh = scratch.config.join("fake-gh-unknown-conflict");
        // Simulates GitHub after `main` advances:
        // - `gh pr view` (GraphQL) stays stuck returning `"mergeable": "UNKNOWN"`.
        // - First `gh api repos/o/r/pulls/30` returns `mergeable: null` (enqueuing
        //   GitHub's background worker).
        // - Second `gh api repos/o/r/pulls/30` returns `mergeable: false, mergeable_state: "dirty"`.
        write_executable(
            &gh,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "api user --jq .login")
    printf 'me\n'
    ;;
  "pr view 30 "*)
    cat <<'JSON'
{{"number":30,"title":"Conflicting after main moved","body":"","state":"OPEN","isDraft":false,"author":{{"login":"me"}},"url":"https://github.com/o/r/pull/30","headRefName":"feat/30","headRefOid":"3030303030303030303030303030303030303030","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:05:00Z","additions":4,"deletions":1,"changedFiles":1,"mergeable":"UNKNOWN","mergeStateStatus":"UNKNOWN","reviewDecision":null,"statusCheckRollup":[],"labels":[]}}
JSON
    ;;
  "api repos/o/r/pulls/30")
    if [ ! -f '{}' ]; then
      printf '1' > '{}'
      printf '{{"state":"open","mergeable":null,"mergeable_state":"unknown","head":{{"sha":"3030303030303030303030303030303030303030"}},"base":{{"ref":"main"}}}}\n'
    else
      printf '{{"state":"open","mergeable":false,"mergeable_state":"dirty","head":{{"sha":"3030303030303030303030303030303030303030"}},"base":{{"ref":"main"}}}}\n'
    fi
    ;;
  "api graphql "*)
    printf '{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"nodes":[]}},"comments":{{"nodes":[]}},"reviews":{{"nodes":[]}}}}}}}}}}\n'
    ;;
  *)
    exit 1
    ;;
esac
"#,
                state_file.display(),
                state_file.display(),
            ),
        );

        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        let worktree = scratch.worktree.clone();
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            core.pick_post = Some(recorder.clone());
            core.pr_viewer = Some("me".into());
            core.hosted.insert(
                "agent-30".into(),
                crate::app_view::agents::Hosted {
                    address: "t30".into(),
                    worktree: worktree.clone(),
                    kind: "antigravity".into(),
                    pid: None,
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 1,
                    seen_turn: 0,
                    session: None,
                    instance: None,
                    created_ms: 1000,
                    notify_on_complete: true,
                },
            );
            let watch = core.pr_watch.entry(pr_url);
            watch.enable_auto_fix(Some("agent-30".into()), "2026-12-07T10:00:00Z".into());
            watch.worktree_path = Some(worktree.clone());
            core.poll_pr(pr_url.into(), cx);
        });

        // First poll probed REST (creating `state_file`) and observed `Unknown`.
        eventually(cx, "first poll completed with Unknown mergeability", |cx| {
            core.read_with(cx, |core, _| {
                !core.pr_work.is_polling(pr_url)
                    && core.pr_work.unknown_mergeable_polls.get(pr_url) == Some(&1)
            })
        });
        assert!(state_file.exists(), "first poll must probe REST endpoint on Unknown");
        assert!(recorder.sent.lock().is_empty());

        // Age status by just over UNKNOWN_MERGEABLE_EVERY (6s < WATCHED_EVERY 30s)
        // and verify `poll_prs` re-polls on the fast 5s cadence rather than waiting 30s.
        core.update(cx, |core, cx| {
            let detail = core.pr_statuses.get(pr_url).and_then(|(_, d)| d.clone());
            core.pr_statuses.insert(
                pr_url.into(),
                (
                    std::time::Instant::now()
                        - super::UNKNOWN_MERGEABLE_EVERY
                        - std::time::Duration::from_secs(1),
                    detail,
                ),
            );
            core.poll_prs(cx);
        });

        eventually(cx, "fast retry resolves REST dirty state and tells agent", |cx| {
            recorder.sent.lock().len() == 1
                && core.read_with(cx, |core, _| {
                    core.pr_watch.get(pr_url).reported_conflict.is_some()
                        && !core.pr_work.unknown_mergeable_polls.contains_key(pr_url)
                })
        });

        let sent = recorder.sent.lock();
        assert_eq!(sent[0].0, "agent-30");
        assert!(
            sent[0].1.contains("has merge conflicts with `main`"),
            "unexpected auto-fix message: {}",
            sent[0].1
        );
    }

    #[gpui_kit::test]
    fn sibling_merge_and_pr_review_conflict_observation_immediately_trigger_autofix(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use tempest_core::pr::review::Mergeable;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let pr_sibling = "https://github.com/o/r/pull/31";
        let pr_observed = "https://github.com/o/r/pull/32";
        let gh = scratch.config.join("fake-gh-sibling");
        write_executable(
            &gh,
            r#"#!/bin/sh
case "$*" in
  "api user --jq .login")
    printf 'me\n'
    ;;
  "pr view 29 "*)
    printf '{"number":29,"title":"Merged PR","body":"","state":"MERGED","isDraft":false,"author":{"login":"me"},"url":"https://github.com/o/r/pull/29","headRefName":"feat/29","headRefOid":"2929292929292929292929292929292929292929","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"UNKNOWN","reviewDecision":null,"statusCheckRollup":[],"labels":[]}\n'
    ;;
  "pr view 31 "*)
    printf '{"number":31,"title":"Sibling PR","body":"","state":"OPEN","isDraft":false,"author":{"login":"me"},"url":"https://github.com/o/r/pull/31","headRefName":"feat/31","headRefOid":"3131313131313131313131313131313131313131","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":2,"deletions":1,"changedFiles":1,"mergeable":"UNKNOWN","mergeStateStatus":"DIRTY","reviewDecision":null,"statusCheckRollup":[],"labels":[]}\n'
    ;;
  "pr view 32 "*)
    printf '{"number":32,"title":"Observed PR","body":"","state":"OPEN","isDraft":false,"author":{"login":"me"},"url":"https://github.com/o/r/pull/32","headRefName":"feat/32","headRefOid":"3232323232323232323232323232323232323232","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":2,"deletions":1,"changedFiles":1,"mergeable":"CONFLICTING","mergeStateStatus":"DIRTY","reviewDecision":null,"statusCheckRollup":[],"labels":[]}\n'
    ;;
  "api graphql "*)
    printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]},"comments":{"nodes":[]},"reviews":{"nodes":[]}}}}}\n'
    ;;
  *)
    exit 1
    ;;
esac
"#,
        );

        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        let worktree = scratch.worktree.clone();
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            core.pick_post = Some(recorder.clone());
            core.pr_viewer = Some("me".into());
            for (url, agent) in [(pr_sibling, "agent-31"), (pr_observed, "agent-32")] {
                let w = core.pr_watch.entry(url);
                w.enable_auto_fix(Some(agent.into()), "2026-12-07T10:00:00Z".into());
                w.worktree_path = Some(worktree.clone());
            }
            // PR #31 was polled 1 second ago as clean before PR #29 merged.
            let mut clean_31 = pr(31, "me", "2026-12-07T10:05:00Z");
            clean_31.head_ref_oid = "3131313131313131313131313131313131313131".into();
            clean_31.base_ref_name = "main".into();
            clean_31.mergeable = Mergeable::Mergeable;
            core.pr_statuses.insert(pr_sibling.into(), (std::time::Instant::now(), Some(clean_31)));

            // Merging PR #29 in `o/r` (even when #29 itself was previously dismissed
            // from the Session panel) confirms #29's MERGED state and supersedes an
            // in-flight pre-merge poll on watched sibling PR #31!
            core.pr_watch.entry("https://github.com/o/r/pull/29").dismissed = true;
            let _stale_inflight = core.pr_work.start_poll(pr_sibling);
            core.on_pr_merge_requested("o", "r", 29, cx);

            // Observing a conflicting detail in PR Review for PR #32 triggers a
            // sequenced poll that notifies agent-32!
            let mut observed_32 = pr(32, "me", "2026-12-07T10:05:00Z");
            observed_32.head_ref_oid = "3232323232323232323232323232323232323232".into();
            observed_32.base_ref_name = "main".into();
            observed_32.mergeable = Mergeable::Conflicting;
            core.on_pr_detail_observed(observed_32, cx);
        });

        eventually(cx, "both sibling merge and PR Review observation notified agents", |cx| {
            recorder.sent.lock().len() == 2
                && core.read_with(cx, |core, _| {
                    core.pr_watch.get(pr_sibling).reported_conflict.is_some()
                        && core.pr_watch.get(pr_observed).reported_conflict.is_some()
                })
        });

        // A late, stale clean PR Review observation must NOT overwrite a newer
        // conflicting watch status or clear `reported_conflict`.
        core.update(cx, |core, cx| {
            let mut stale_clean_32 = pr(32, "me", "2026-12-07T10:05:00Z");
            stale_clean_32.head_ref_oid = "3232323232323232323232323232323232323232".into();
            stale_clean_32.base_ref_name = "main".into();
            stale_clean_32.mergeable = Mergeable::Mergeable;
            core.on_pr_detail_observed(stale_clean_32, cx);
        });
        core.read_with(cx, |core, _| {
            assert!(
                core.pr_watch.get(pr_observed).reported_conflict.is_some(),
                "stale clean PR Review detail must not clear reported_conflict"
            );
            assert_eq!(
                core.pr_statuses
                    .get(pr_observed)
                    .and_then(|(_, d)| d.as_ref())
                    .map(|d| d.mergeable),
                Some(Mergeable::Conflicting)
            );
        });

        let sent = recorder.sent.lock();
        assert!(sent.iter().any(|(id, msg)| id == "agent-31" && msg.contains("#31")));
        assert!(sent.iter().any(|(id, msg)| id == "agent-32" && msg.contains("#32")));
        drop(sent);

        // If `gh pr merge` fails with a conflict at head H and `main` resolves the
        // conflict before a `Conflicting` poll is observed, `merge_tried` is cleared
        // so Merge when ready retries and merges the same head H.
        let pr_retry = "https://github.com/o/r/pull/33";
        let merge_flag = scratch.config.join("merge-33-tried");
        let merged_done = scratch.config.join("merge-33-succeeded");
        let gh_retry = scratch.config.join("fake-gh-merge-retry");
        write_executable(
            &gh_retry,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "api user --jq .login")
    printf 'me\n'
    ;;
  "repo view o/r "*)
    printf '{{"squashMergeAllowed":true}}\n'
    ;;
  "pr merge 33 "*)
    if [ ! -f '{}' ]; then
      printf '1' > '{}'
      printf 'GraphQL: Merge conflict (mergePullRequest)\n' >&2
      exit 1
    fi
    printf '1' > '{}'
    exit 0
    ;;
  "pr view 33 "*)
    if [ -f '{}' ]; then
      printf '{{"number":33,"title":"Retry merge","body":"","state":"MERGED","isDraft":false,"author":{{"login":"me"}},"url":"https://github.com/o/r/pull/33","headRefName":"feat/33","headRefOid":"3333333333333333333333333333333333333333","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"UNKNOWN","reviewDecision":null,"statusCheckRollup":[],"labels":[]}}\n'
    else
      printf '{{"number":33,"title":"Retry merge","body":"","state":"OPEN","isDraft":false,"author":{{"login":"me"}},"url":"https://github.com/o/r/pull/33","headRefName":"feat/33","headRefOid":"3333333333333333333333333333333333333333","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":null,"statusCheckRollup":[{{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"}}],"labels":[]}}\n'
    fi
    ;;
  *)
    exit 1
    ;;
esac
"#,
                merge_flag.display(),
                merge_flag.display(),
                merged_done.display(),
                merged_done.display(),
            ),
        );
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh_retry.to_string_lossy().into_owned());
            let w = core.pr_watch.entry(pr_retry);
            w.merge_when_ready = true;
            core.poll_pr(pr_retry.into(), cx);
        });
        eventually(cx, "same-head merge retried and succeeded after transient conflict", |cx| {
            merged_done.exists()
                && core.read_with(cx, |core, _| core.pr_watch.get(pr_retry).finished)
        });
    }

    /// One let go of while GitHub is asked how to merge it is not merged.
    #[gpui_kit::test]
    fn merge_when_ready_turned_off_meanwhile_does_not_merge(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });
        let merged = scratch.config.join("merged-34");
        let gh = scratch.config.join("fake-gh-merge-34");
        let script = r#"#!/bin/sh
case "$*" in
"repo view "*) echo '{"squashMergeAllowed":true}' ;;
"pr merge "*) : > "$(dirname "$0")/merged-34" ;;
*) exit 1 ;;
esac
"#;
        write_executable(&gh, script);
        let url = "https://github.com/o/r/pull/34";
        let start = |core: &mut super::AppCore, cx: &mut gpui_kit::Context<super::AppCore>| {
            core.pr_watch.entry(url).merge_when_ready = true;
            let mut detail = pr(34, "me", "2026-12-04T10:05:00Z");
            (detail.owner, detail.repo) = ("o".into(), "r".into());
            core.merge_when_ready(url, &detail, "3".repeat(40), cx);
        };
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            start(core, cx);
            // Before GitHub has answered.
            core.pr_watch.entry(url).merge_when_ready = false;
        });
        eventually(cx, "it is said not to be merged", |cx| {
            core.read_with(cx, |core, _| {
                core.notice.as_deref().is_some_and(|said| said.starts_with("Did not merge #34"))
            })
        });
        assert!(!merged.exists());
        core.update(cx, start);
        eventually(cx, "left on, it is merged", |_| merged.exists());
    }

    #[gpui_kit::test]
    fn discover_branch_prs_tracks_pr_checkouts_including_forks_non_origin_and_branch_switches(
        cx: &mut TestAppContext,
    ) {
        use super::super::test_support::git;
        use tempest_core::worktree::Worktree;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        git(&scratch.repo, &["remote", "add", "origin", "https://github.com/acme/demo.git"]);
        git(
            &scratch.repo,
            &["remote", "add", "upstream", "https://github.com/org/upstream-repo.git"],
        );

        let root = scratch._dir.path().canonicalize().unwrap();
        let fork_wt_dir = root.join("pr-42-fork-pr");
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "tempest/pr-42", &fork_wt_dir.to_string_lossy()],
        );
        let fork_wt = fork_wt_dir.canonicalize().unwrap().to_string_lossy().into_owned();

        let upstream_wt_dir = root.join("pr-88-upstream-draft");
        git(
            &scratch.repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "tempest/pr-upstream-88",
                &upstream_wt_dir.to_string_lossy(),
            ],
        );
        let upstream_wt = upstream_wt_dir.canonicalize().unwrap().to_string_lossy().into_owned();

        let fork_url = "https://github.com/acme/demo/pull/42";
        let upstream_url = "https://github.com/org/upstream-repo/pull/88";

        let list_file = scratch.config.join("gh-list-pr-checkout.json");
        std::fs::write(
            &list_file,
            format!(
                r#"[{{"number": 42, "url": "{fork_url}", "title": "Fork PR checkout", "state": "OPEN", "isDraft": false, "headRefName": "main", "isCrossRepository": true}}]"#
            ),
        )
        .unwrap();

        let gh = scratch.config.join("fake-gh-pr-checkout");
        write_executable(
            &gh,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "pr list "*)
    cat '{}'
    ;;
  "pr view 88 --repo org/upstream-repo --json number,url,title,state,isDraft")
    printf '{{"number":88,"url":"{upstream_url}","title":"Upstream draft PR","state":"OPEN","isDraft":true}}\n'
    ;;
  *)
    exit 1
    ;;
esac
"#,
                list_file.display()
            ),
        );

        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            let list = core.worktrees.entry(repo_id).or_default();
            list.push(Worktree {
                id: "wt-pr-42".into(),
                name: "pr-42-fork-pr".into(),
                path: fork_wt.clone(),
                repo_path: repo_path.clone(),
                title: None,
            });
            list.push(Worktree {
                id: "wt-pr-88".into(),
                name: "pr-88-upstream-draft".into(),
                path: upstream_wt.clone(),
                repo_path,
                title: None,
            });
            cx.notify();
        });

        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "both PR checkout worktrees discovered", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_open_prs(&fork_wt).len() == 1
                    && core.sidebar_open_prs(&upstream_wt).len() == 1
            })
        });
        cx.run_until_parked();

        core.read_with(cx, |core, _| {
            let fork_prs = core.sidebar_open_prs(&fork_wt);
            assert_eq!(fork_prs[0].number, 42);
            assert_eq!(fork_prs[0].url, fork_url);
            assert_eq!(fork_prs[0].title, "Fork PR checkout");
            assert!(!fork_prs[0].is_draft);

            let upstream_prs = core.sidebar_open_prs(&upstream_wt);
            assert_eq!(upstream_prs[0].number, 88);
            assert_eq!(upstream_prs[0].url, upstream_url);
            assert_eq!(upstream_prs[0].title, "Upstream draft PR");
            assert!(upstream_prs[0].is_draft);

            // Review PR checkouts must never be remembered as pushable OpenPrState
            // or claimed as authoritative targets by pr_worktree_path.
            assert!(core.worktree_pr_state(&fork_wt).is_none());
            assert!(core.worktree_pr_state(&upstream_wt).is_none());
            assert!(core.pr_worktree_path(fork_url).is_none());
            assert!(core.pr_worktree_path(upstream_url).is_none());
            // The default `main` worktree must not pick up the fork PR whose headRefName is `main`.
            assert!(core.sidebar_open_prs(&scratch.worktree).is_empty());
        });

        // Sidebar actually renders both PR badges.
        assert!(cx.debug_bounds("worktree-pr-wt-pr-42").is_some());
        assert!(cx.debug_bounds("worktree-pr-wt-pr-88").is_some());

        // Switching the PR checkout worktree to another branch immediately hides its badge.
        core.update(cx, |core, cx| {
            core.sidebar_info.entry(fork_wt.clone()).or_default().bookmark_name =
                Some("my-other-branch".into());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(core.read_with(cx, |core, _| core.sidebar_open_prs(&fork_wt).is_empty()));
        assert!(cx.debug_bounds("worktree-pr-wt-pr-42").is_none());

        // Restore sidebar_info, then simulate PR #42 closing/merging so it disappears on scan.
        core.update(cx, |core, _| {
            core.sidebar_info.remove(&fork_wt);
        });
        std::fs::write(&list_file, "[]").unwrap();
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "closed fork PR checkout badge cleared", |cx| {
            core.read_with(cx, |core, _| core.sidebar_open_prs(&fork_wt).is_empty())
        });

        // F8: An ordinary branch named `tempest/pr-fix-42` (no `fix` remote) must keep
        // its own open same-repository PR #91 instead of being skipped or hijacked.
        let ordinary_wt_dir = root.join("ordinary-pr-fix-42");
        git(
            &scratch.repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "tempest/pr-fix-42",
                &ordinary_wt_dir.to_string_lossy(),
            ],
        );
        git(&scratch.repo, &["config", "branch.tempest/pr-fix-42.pushRemote", "origin"]);
        let ordinary_wt = ordinary_wt_dir.canonicalize().unwrap().to_string_lossy().into_owned();
        let pr91_url = "https://github.com/acme/demo/pull/91";
        std::fs::write(
            &list_file,
            format!(
                r#"[{{"number": 91, "url": "{pr91_url}", "title": "Real PR on tempest/pr-fix-42", "state": "OPEN", "isDraft": false, "headRefName": "tempest/pr-fix-42", "isCrossRepository": false}}]"#
            ),
        )
        .unwrap();
        core.update(cx, |core, cx| {
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            core.worktrees.entry(repo_id).or_default().push(Worktree {
                id: "wt-pr-91".into(),
                name: "ordinary-pr-fix-42".into(),
                path: ordinary_wt.clone(),
                repo_path,
                title: None,
            });
            core.discover_branch_prs(cx);
        });
        eventually(cx, "ordinary tempest/pr-fix-42 branch discovers its real PR #91", |cx| {
            core.read_with(cx, |core, _| {
                core.sidebar_open_prs(&ordinary_wt)
                    .first()
                    .is_some_and(|p| p.number == 91 && p.url == pr91_url)
            })
        });

        // If a `tempest/pr-92` branch falls through to the review-checkout fallback
        // because its snapshotted push target (`old-name`) had no PR, and the push
        // mapping changes to `new-name` while `gh` runs, the stale review-checkout
        // fallback result (#92) must be dropped by post-`gh` verification.
        let race_wt_dir = root.join("race-pr-92");
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "tempest/pr-92", &race_wt_dir.to_string_lossy()],
        );
        git(
            &scratch.repo,
            &["config", "remote.origin.push", "refs/heads/tempest/pr-92:refs/heads/old-name"],
        );
        let race_wt = race_wt_dir.canonicalize().unwrap().to_string_lossy().into_owned();
        let gh_race = scratch.config.join("fake-gh-review-fallback-race");
        let sh_quote =
            |path: &std::path::Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
        // Make `pr list` omit #92 so `lookup_review_checkout_pr` invokes `gh pr view 92`,
        // which mutates `remote.origin.push` mid-lookup.
        write_executable(
            &gh_race,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "pr list"*)
    printf '[{{"number":77,"url":"https://github.com/acme/demo/pull/77","title":"New mapping PR 77","state":"OPEN","isDraft":false,"headRefName":"new-name","isCrossRepository":false}}]\n'
    ;;
  "pr view 92 "*)
    git -C {repo} config remote.origin.push refs/heads/tempest/pr-92:refs/heads/new-name
    printf '{{"number":92,"url":"https://github.com/acme/demo/pull/92","title":"Other PR 92","state":"OPEN","isDraft":false,"headRefName":"someone/other","isCrossRepository":false}}\n'
    ;;
  *)
    printf '[]\n'
    ;;
esac
"#,
                repo = sh_quote(&scratch.repo),
            ),
        );
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh_race.to_string_lossy().into_owned());
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            core.worktrees.entry(repo_id).or_default().push(Worktree {
                id: "wt-race-pr-92".into(),
                name: "race-pr-92".into(),
                path: race_wt.clone(),
                repo_path,
                title: None,
            });
            core.discover_branch_prs(cx);
        });
        eventually(cx, "race-pr-92 discovery settled", |cx| {
            core.read_with(cx, |core, _| core.pr_work.scanning_branches == 0)
        });
        core.read_with(cx, |core, _| {
            assert!(
                core.sidebar_open_prs(&race_wt).is_empty(),
                "stale review-checkout fallback #92 must be dropped when push mapping changed mid-lookup"
            );
        });
    }

    #[gpui_kit::test]
    fn discover_branch_prs_tracks_jj_pr_checkouts_with_remote_bookmarks_upstream_and_custom_names(
        cx: &mut TestAppContext,
    ) {
        use std::process::Command;

        use tempest_core::worktree::{PrCheckoutLink, SourceRepo, Worktree};

        let real_jj = match tempest_core::config::PathResolver::default().resolve("jj", None) {
            Ok(path) => path,
            Err(_) => {
                eprintln!("skipped: jj is not installed");
                return;
            }
        };

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let root = scratch._dir.path().canonicalize().unwrap();
        let xdg_config = root.join("xdg-config");
        std::fs::create_dir_all(&xdg_config).unwrap();
        let jj_shim = scratch.config.join("jj-shim");
        write_executable(
            &jj_shim,
            &format!(
                "#!/bin/sh\nexec env HOME='{}' XDG_CONFIG_HOME='{}' JJ_USER=Test JJ_EMAIL=test@example.com '{}' \"$@\"\n",
                root.display(),
                xdg_config.display(),
                real_jj.display()
            ),
        );
        let bare = root.join("jj-origin.git");
        let seed = root.join("jj-seed");
        let jj_repo = root.join("jj-repo");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&seed).unwrap();

        let run = |cwd: &std::path::Path, cmd: &str, args: &[&str]| {
            let bin =
                if cmd == "jj" { jj_shim.to_string_lossy().into_owned() } else { cmd.to_owned() };
            let out = Command::new(&bin).args(args).current_dir(cwd).output().unwrap();
            assert!(
                out.status.success(),
                "{cmd} {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run(&bare, "git", &["init", "--bare", "-q", "-b", "main"]);
        run(&seed, "git", &["init", "-q", "-b", "main"]);
        run(&seed, "git", &["config", "user.name", "Test"]);
        run(&seed, "git", &["config", "user.email", "test@example.com"]);
        std::fs::write(seed.join("base.txt"), "base\n").unwrap();
        run(&seed, "git", &["add", "."]);
        run(&seed, "git", &["commit", "-q", "-m", "base"]);
        run(&seed, "git", &["remote", "add", "origin", &bare.to_string_lossy()]);
        run(&seed, "git", &["push", "-q", "-u", "origin", "main"]);
        // Create a remote branch `feature` (so `jj` imports `feature@origin` on the PR head commit).
        run(&seed, "git", &["checkout", "-q", "-b", "feature"]);
        std::fs::write(seed.join("feat.txt"), "feat\n").unwrap();
        run(&seed, "git", &["add", "."]);
        run(&seed, "git", &["commit", "-q", "-m", "pr head"]);
        let pr_oid = run(&seed, "git", &["rev-parse", "HEAD"]);
        run(&seed, "git", &["push", "-q", "origin", "feature"]);

        run(
            &root,
            "jj",
            &["--quiet", "git", "clone", &bare.to_string_lossy(), &jj_repo.to_string_lossy()],
        );
        run(
            &jj_repo,
            "jj",
            &["--quiet", "git", "remote", "set-url", "origin", "https://github.com/me/fork.git"],
        );

        // 1. Custom-named jj workspace checked out on `pr_oid` (whose @- has `feature@origin`)
        //    for an upstream PR `org/upstream#88`.
        let review_ws = root.join("review-login");
        run(
            &jj_repo,
            "jj",
            &[
                "--quiet",
                "workspace",
                "add",
                &review_ws.to_string_lossy(),
                "--name",
                "review-login",
            ],
        );
        run(&review_ws, "jj", &["--quiet", "new", &pr_oid]);
        let review_ws_str = review_ws.canonicalize().unwrap().to_string_lossy().into_owned();

        // 2. Ordinary bookmarkless jj workspace named `pr-12-cleanup` (NOT a PR checkout).
        let ordinary_ws = root.join("pr-12-cleanup");
        run(
            &jj_repo,
            "jj",
            &[
                "--quiet",
                "workspace",
                "add",
                &ordinary_ws.to_string_lossy(),
                "--name",
                "pr-12-cleanup",
            ],
        );
        let ordinary_ws_str = ordinary_ws.canonicalize().unwrap().to_string_lossy().into_owned();

        let upstream_url = "https://github.com/org/upstream/pull/88";
        let gh = scratch.config.join("fake-gh-jj-pr-checkout");
        write_executable(
            &gh,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "pr list --repo me/fork "*)
    printf '[{{"number":12,"url":"https://github.com/me/fork/pull/12","title":"Unrelated origin 12","state":"OPEN","isDraft":false,"headRefName":"other","isCrossRepository":false}},{{"number":88,"url":"https://github.com/me/fork/pull/88","title":"Wrong origin 88","state":"OPEN","isDraft":false,"headRefName":"other88","isCrossRepository":false}}]\n'
    ;;
  "pr view 88 --repo org/upstream --json number,url,title,state,isDraft")
    printf '{{"number":88,"url":"{upstream_url}","title":"Real upstream PR","state":"OPEN","isDraft":false}}\n'
    ;;
  *)
    exit 1
    ;;
esac
"#
            ),
        );

        let jj_repo_str = jj_repo.canonicalize().unwrap().to_string_lossy().into_owned();
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh.to_string_lossy().into_owned());
            core.config.jj_path = Some(jj_shim.to_string_lossy().into_owned());
            core.repos = vec![SourceRepo {
                id: "jj-repo".into(),
                path: jj_repo_str.clone(),
                name: "jj-repo".into(),
                is_expanded: true,
                vcs_type: tempest_core::types::VcsType::Jj,
                is_colocated: false,
            }];
            core.worktrees.clear();
            core.worktrees.insert(
                "jj-repo".into(),
                vec![
                    Worktree {
                        id: "jj-review".into(),
                        name: "review-login".into(),
                        path: review_ws_str.clone(),
                        repo_path: jj_repo_str.clone(),
                        title: None,
                    },
                    Worktree {
                        id: "jj-ordinary".into(),
                        name: "pr-12-cleanup".into(),
                        path: ordinary_ws_str.clone(),
                        repo_path: jj_repo_str.clone(),
                        title: None,
                    },
                ],
            );
            core.pr_checkouts.insert(
                review_ws_str.clone(),
                PrCheckoutLink {
                    repo_slug: "org/upstream".into(),
                    number: 88,
                    url: upstream_url.into(),
                    branch: None,
                    head_oid: pr_oid.clone(),
                },
            );
            cx.notify();
        });

        // F1, F2, F3, F4, F7: `review-login` resolves to `org/upstream#88` (NOT `me/fork#88`)
        // even though @- has `feature@origin` and its folder name is custom, while
        // `pr-12-cleanup` gets NO fake PR #12 badge.
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "jj PR checkout discovered from persisted link", |cx| {
            core.read_with(cx, |core, _| core.sidebar_open_prs(&review_ws_str).len() == 1)
        });
        core.read_with(cx, |core, _| {
            let prs = core.sidebar_open_prs(&review_ws_str);
            assert_eq!(prs[0].number, 88);
            assert_eq!(prs[0].url, upstream_url);
            assert_eq!(prs[0].title, "Real upstream PR");
            assert!(
                core.sidebar_open_prs(&ordinary_ws_str).is_empty(),
                "ordinary bookmarkless jj workspace named pr-12-cleanup must not get a PR badge"
            );
            assert!(core.worktree_pr_state(&review_ws_str).is_none());
        });

        // Moving `@` to an unrelated revision (`main@origin`) clears the PR checkout badge.
        run(&review_ws, "jj", &["--quiet", "new", "main@origin"]);
        core.update(cx, |core, cx| core.discover_branch_prs(cx));
        eventually(cx, "jj PR checkout badge cleared after moving off PR revision", |cx| {
            core.read_with(cx, |core, _| core.sidebar_open_prs(&review_ws_str).is_empty())
        });
    }

    fn conflicting_pr(number: u64) -> review::Detail {
        let json = serde_json::json!({
            "number": number,
            "title": format!("PR #{number}"),
            "state": "OPEN",
            "author": { "login": "me" },
            "createdAt": "2026-12-07T10:05:00Z",
            "url": format!("https://github.com/o/r/pull/{number}"),
            "headRefOid": format!("{number:040x}"),
            "baseRefName": "main",
            "mergeable": "CONFLICTING",
        });
        review::parse_detail(&json.to_string(), "o", "r").unwrap()
    }

    #[gpui_kit::test]
    fn auto_fix_trouble_notice_names_pr_and_allows_turning_off_from_notice(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use std::sync::Arc;
        use tempest_core::pr::watch::WatchStore;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let worktree = scratch.worktree.clone();
        let listed_url = "https://github.com/o/r/pull/42";
        let orphan_url = "https://github.com/o/r/pull/43";
        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });

        // 1. PR on a listed worktree with no running agent -> notice names PR and
        //    worktree, offers Go to Worktree + View PR + Turn off Auto-fix + Dismiss.
        core.update(cx, |core, cx| {
            core.pick_post = Some(recorder.clone());
            core.pr_viewer = Some("me".into());
            let watch = core.pr_watch.entry(listed_url);
            watch.auto_fix = true;
            watch.worktree_path = Some(worktree.clone());
            watch.agent_id = None;
            core.act_on_pr(listed_url, &conflicting_pr(42), None, cx);
        });
        cx.run_until_parked();

        let notice = core.read_with(cx, |core, _| core.notice.clone_text().unwrap_or_default());
        assert!(notice.contains("o/r#42"), "expected PR ref in notice: {notice}");
        assert!(
            notice.contains("no agent is running"),
            "expected missing-agent explanation: {notice}"
        );
        assert!(cx.debug_bounds("notice-autofix-go-worktree").is_some());
        assert!(cx.debug_bounds("notice-autofix-view-pr").is_some());
        assert!(cx.debug_bounds("notice-autofix-turn-off").is_some());
        assert!(cx.debug_bounds("notice-dismiss").is_some());

        // Clicking Dismiss hides the notice without changing auto_fix.
        let dismiss = cx.debug_bounds("notice-dismiss").unwrap().center();
        cx.simulate_click(dismiss, Modifiers::default());
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            assert!(core.notice.is_none());
            assert!(core.pr_watch.get(listed_url).auto_fix);
            assert!(core.pr_work.fix_trouble.contains_key(listed_url));
        });

        // 2. Orphaned PR whose worktree is no longer open in Tempest -> notice names PR,
        //    omits Go to Worktree, offers View PR + Turn off Auto-fix.
        let missing_wt = scratch._dir.path().join("deleted-wt").to_string_lossy().into_owned();
        core.update(cx, |core, cx| {
            let watch = core.pr_watch.entry(orphan_url);
            watch.auto_fix = true;
            watch.worktree_path = Some(missing_wt.clone());
            watch.agent_id = None;
            core.act_on_pr(orphan_url, &conflicting_pr(43), None, cx);
        });
        cx.run_until_parked();

        let notice = core.read_with(cx, |core, _| core.notice.clone_text().unwrap_or_default());
        assert!(notice.contains("o/r#43"), "expected PR ref in orphan notice: {notice}");
        assert!(
            notice.contains("no longer open in Tempest"),
            "expected missing-worktree explanation: {notice}"
        );
        assert!(cx.debug_bounds("notice-autofix-go-worktree").is_none());
        assert!(cx.debug_bounds("notice-autofix-view-pr").is_some());
        assert!(cx.debug_bounds("notice-autofix-turn-off").is_some());

        // Clicking Turn off Auto-fix disables auto_fix, clears trouble & notice, and persists.
        let turn_off = cx.debug_bounds("notice-autofix-turn-off").unwrap().center();
        cx.simulate_click(turn_off, Modifiers::default());
        eventually(cx, "auto-fix turned off and saved to pr-watch.json", |cx| {
            let saved = WatchStore::load(scratch.config.join("pr-watch.json"));
            !saved.get(orphan_url).auto_fix
                && core.read_with(cx, |core, _| {
                    !core.pr_watch.get(orphan_url).auto_fix
                        && core.notice.is_none()
                        && core.active_notice_action().is_none()
                        && !core.pr_work.fix_trouble.contains_key(orphan_url)
                })
        });

        // Subsequent polls do not re-trigger the notice.
        core.update(cx, |core, cx| {
            core.act_on_pr(orphan_url, &conflicting_pr(43), None, cx);
        });
        cx.run_until_parked();
        core.read_with(cx, |core, _| assert!(core.notice.is_none()));
    }

    #[gpui_kit::test]
    fn auto_fix_notice_navigation_overwrite_and_resolution_clear_actions(cx: &mut TestAppContext) {
        use gpui_kit::Modifiers;
        use std::sync::Arc;
        use tempest_core::worktree::Worktree;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let wt2_dir = scratch._dir.path().join("wt-two");
        std::fs::create_dir_all(&wt2_dir).unwrap();
        let wt2 = wt2_dir.to_string_lossy().into_owned();
        let pr_url = "https://github.com/o/r/pull/44";
        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });

        core.update(cx, |core, cx| {
            core.pick_post = Some(recorder.clone());
            core.pr_viewer = Some("me".into());
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            core.worktrees.entry(repo_id).or_default().push(Worktree {
                id: "wt-two".into(),
                name: "wt-two".into(),
                path: wt2.clone(),
                repo_path,
                title: Some("Feature Two".into()),
            });
            let watch = core.pr_watch.entry(pr_url);
            watch.auto_fix = true;
            watch.worktree_path = Some(wt2.clone());
            watch.agent_id = None;
            core.act_on_pr(pr_url, &conflicting_pr(44), None, cx);
        });
        cx.run_until_parked();

        let notice = core.read_with(cx, |core, _| core.notice.clone_text().unwrap_or_default());
        assert!(notice.contains("o/r#44 (Feature Two)"), "unexpected notice: {notice}");

        // Overwriting `core.notice` with a plain string must never attach stale Auto-fix buttons.
        core.update(cx, |core, cx| {
            core.notice.set("Unrelated notice".into());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(core.read_with(cx, |core, _| core.active_notice_action().is_none()));
        assert!(cx.debug_bounds("notice-autofix-turn-off").is_none());

        // Re-trigger trouble (clear fix_trouble first so it posts again) and click Go to Worktree.
        core.update(cx, |core, cx| {
            core.pr_work.fix_trouble.remove(pr_url);
            core.act_on_pr(pr_url, &conflicting_pr(44), None, cx);
        });
        cx.run_until_parked();
        let go_btn = cx.debug_bounds("notice-autofix-go-worktree").unwrap().center();
        cx.simulate_click(go_btn, Modifiers::default());
        eventually(cx, "Go to Worktree switched selection and dismissed notice", |cx| {
            view.read_with(cx, |app, cx| {
                app.selected.as_deref() == Some(wt2.as_str()) && app.core.read(cx).notice.is_none()
            })
        });

        // Once the PR merges, any remaining fix_trouble and notice are automatically cleared.
        core.update(cx, |core, cx| {
            core.pr_work.fix_trouble.remove(pr_url);
            core.act_on_pr(pr_url, &conflicting_pr(44), None, cx);
        });
        cx.run_until_parked();
        assert!(core.read_with(cx, |core, _| core.notice.is_some()));

        let merged = review::parse_detail(
            &serde_json::json!({
                "number": 44,
                "state": "MERGED",
                "author": { "login": "me" },
                "createdAt": "2026-12-07T10:05:00Z",
                "url": pr_url,
            })
            .to_string(),
            "o",
            "r",
        )
        .unwrap();
        core.update(cx, |core, cx| core.act_on_pr(pr_url, &merged, None, cx));
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            assert!(core.notice.is_none(), "merged PR should clear Auto-fix notice");
            assert!(!core.pr_work.fix_trouble.contains_key(pr_url));
        });
    }

    #[gpui_kit::test]
    fn forget_pr_worktree_state_disables_autofix_and_auto_archive_and_replays_preload(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::pr::watch::{Watch, WatchStore};

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let wt = scratch._dir.path().join("ephemeral-wt").to_string_lossy().into_owned();
        let pr_url = "https://github.com/o/r/pull/51";

        // 1. Ephemeral forget (as before an archive runs) preserves persisted watches;
        //    unbinding after removal succeeds disables auto_fix & auto_archive, marks
        //    defaults_opted_out, clears worktree/agent bindings and trouble notice, while
        //    preserving merge_when_ready and manual check-run receipts.
        core.update(cx, |core, cx| {
            let watch = core.pr_watch.entry(pr_url);
            watch.auto_fix = true;
            watch.auto_archive = true;
            watch.merge_when_ready = true;
            watch.worktree_path = Some(wt.clone());
            watch.agent_id = Some("dead-agent-51".into());
            watch.record_manual_check_runs(&["head51\0ci".into()]);
            core.fix_trouble(
                pr_url,
                "Auto-fix for o/r#51 could not reach its agent".into(),
                Some(wt.clone()),
                Some("dead-agent-51".into()),
                cx,
            );
            core.forget_pr_worktree_state(&wt);
        });
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr_url);
            assert!(w.auto_fix, "failed archive must not lose persisted auto_fix");
            assert!(w.auto_archive, "failed archive must not lose persisted auto_archive");
            assert_eq!(w.worktree_path.as_deref(), Some(wt.as_str()));
        });
        core.update(cx, |core, cx| core.unbind_pr_watches_for_worktree(&wt, cx));
        eventually(cx, "forgotten worktree watch changes saved", |_cx| {
            let saved = WatchStore::load(scratch.config.join("pr-watch.json"));
            let w = saved.get(pr_url);
            !w.auto_fix
                && !w.auto_archive
                && w.merge_when_ready
                && w.worktree_path.is_none()
                && w.defaults_opted_out
        });
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr_url);
            assert!(!w.auto_fix);
            assert!(!w.auto_archive);
            assert!(w.merge_when_ready);
            assert!(w.defaults_opted_out);
            assert!(!w.is_receipt_only());
            assert!(w.worktree_path.is_none());
            assert!(w.agent_id.is_none());
            assert!(w.manually_sent_check_runs.contains("head51\0ci"));
            assert!(!core.pr_work.fix_trouble.contains_key(pr_url));
            assert!(core.notice.is_none());
        });

        // 2. Pre-load path: unbinding a worktree before pr-watch.json finishes loading
        //    replays cleanly onto the loaded store.
        let wt_pre = scratch._dir.path().join("preload-wt").to_string_lossy().into_owned();
        let pr_pre = "https://github.com/o/r/pull/52";
        core.update(cx, |core, cx| {
            core.pr_work.loaded = false;
            core.pr_watch = WatchStore::empty(scratch.config.join("pr-watch.json"));
            core.unbind_pr_watches_for_worktree(&wt_pre, cx);
            let mut from_disk = WatchStore::empty(scratch.config.join("pr-watch.json"));
            from_disk.prs.insert(
                pr_pre.into(),
                Watch {
                    auto_fix: true,
                    auto_archive: true,
                    merge_when_ready: true,
                    worktree_path: Some(wt_pre.clone()),
                    agent_id: Some("agent-52".into()),
                    ..Watch::default()
                },
            );
            core.merge_loaded_pr_watch(from_disk, cx);
        });
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr_pre);
            assert!(!w.auto_fix, "pre-load unbind must disable auto_fix on loaded watch");
            assert!(!w.auto_archive, "pre-load unbind must disable auto_archive on loaded watch");
            assert!(w.merge_when_ready, "pre-load unbind must preserve merge_when_ready");
            assert!(w.defaults_opted_out);
            assert!(w.worktree_path.is_none());
            assert!(w.agent_id.is_none());
        });
    }

    #[gpui_kit::test]
    fn settings_watched_pull_requests_lists_active_watches_and_turns_off_autofix_or_stops_watching(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let pr_trouble = "https://github.com/o/r/pull/71";
        let pr_healthy = "https://github.com/o/r/pull/72";
        let worktree = scratch.worktree.clone();
        let missing_wt = scratch._dir.path().join("gone-wt").to_string_lossy().into_owned();

        core.update(cx, |core, cx| {
            let w1 = core.pr_watch.entry(pr_trouble);
            w1.auto_fix = true;
            w1.merge_when_ready = true;
            w1.worktree_path = Some(missing_wt.clone());
            core.pr_work
                .fix_trouble
                .insert(pr_trouble.into(), "Auto-fix for o/r#71 has no worktree.".into());

            let w2 = core.pr_watch.entry(pr_healthy);
            w2.auto_fix = true;
            w2.worktree_path = Some(worktree.clone());
            cx.notify();
        });

        view.update_in(cx, |app, window, cx| app.open_settings_on_page("agents", window, cx));
        cx.run_until_parked();
        let settings_state = view
            .read_with(cx, |app, _| app.settings_state.clone())
            .expect("settings state created");
        settings_state.update_in(cx, |state, window, cx| {
            state.set_query("watched", window, cx);
        });
        cx.run_until_parked();

        // Troubled PR (#71) sorts first (index 0) and has View PR + Turn off Auto-fix + Stop all.
        assert!(cx.debug_bounds("watched-pr-view-0").is_some());
        assert!(cx.debug_bounds("watched-pr-autofix-off-0").is_some());
        assert!(cx.debug_bounds("watched-pr-stop-0").is_some());
        // Healthy PR (#72) on listed worktree is index 1 and has Go to Worktree + Turn off Auto-fix.
        assert!(cx.debug_bounds("watched-pr-go-worktree-1").is_some());
        assert!(cx.debug_bounds("watched-pr-autofix-off-1").is_some());
        assert!(cx.debug_bounds("watched-pr-stop-1").is_none());

        // Turn off Auto-fix on #71: keeps merge_when_ready active, clears trouble.
        let btn = cx.debug_bounds("watched-pr-autofix-off-0").unwrap().center();
        cx.simulate_click(btn, Modifiers::default());
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            let w1 = core.pr_watch.get(pr_trouble);
            assert!(!w1.auto_fix);
            assert!(w1.merge_when_ready);
            assert!(!core.pr_work.fix_trouble.contains_key(pr_trouble));
        });

        // Now neither PR has trouble, so #71 stays at index 0 (by URL) with Stop watching.
        assert!(cx.debug_bounds("watched-pr-autofix-off-0").is_none());
        let stop_btn = cx.debug_bounds("watched-pr-stop-0").unwrap().center();
        cx.simulate_click(stop_btn, Modifiers::default());
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            assert!(!core.pr_watch.get(pr_trouble).is_active());
        });

        // #72 shifts to index 0; turning off Auto-fix leaves no active watched PRs.
        let off_72 = cx.debug_bounds("watched-pr-autofix-off-0").unwrap().center();
        cx.simulate_click(off_72, Modifiers::default());
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            assert!(!core.pr_watch.get(pr_healthy).is_active());
        });
    }

    #[gpui_kit::test]
    fn auto_fix_edge_cases_rename_opt_out_worktree_scoped_focus_exact_keys_and_redaction(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::worktree::Worktree;

        // F9 / F3: Embedded URL credentials and query strings are stripped while
        // scheme-less PR references like `#42` stay intact.
        assert_eq!(
            super::pr_ref_label("https://user:ghp_example123@github.com/o/r/pull/42?token=abc#x"),
            "https://github.com/o/r/pull/42"
        );
        assert_eq!(super::pr_ref_label("https://github.com/o/r/pull/42"), "o/r#42");
        assert_eq!(super::pr_ref_label("#42"), "#42");

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let wt_a = scratch._dir.path().join("wt-a").to_string_lossy().into_owned();
        let wt_b = scratch._dir.path().join("wt-b").to_string_lossy().into_owned();
        let wt_a_renamed = scratch._dir.path().join("wt-a-renamed").to_string_lossy().into_owned();
        std::fs::create_dir_all(&wt_a).unwrap();
        std::fs::create_dir_all(&wt_b).unwrap();
        std::fs::create_dir_all(&wt_a_renamed).unwrap();

        // F2: Renaming a worktree migrates the active Auto-fix notice's worktree path.
        let pr_rename = "https://github.com/o/r/pull/81";
        core.update(cx, |core, cx| {
            let repo_id = core.repos[0].id.clone();
            let repo_path = core.repos[0].path.clone();
            core.worktrees.entry(repo_id).or_default().extend([
                Worktree {
                    id: "wt-a".into(),
                    name: "wt-a".into(),
                    path: wt_a.clone(),
                    repo_path: repo_path.clone(),
                    title: None,
                },
                Worktree {
                    id: "wt-b".into(),
                    name: "wt-b".into(),
                    path: wt_b.clone(),
                    repo_path,
                    title: None,
                },
            ]);
            core.fix_trouble(
                pr_rename,
                "Auto-fix for o/r#81 has news.".into(),
                Some(wt_a.clone()),
                None,
                cx,
            );
            // Simulate worktree list updating + rename migration.
            for list in core.worktrees.values_mut() {
                if let Some(wt) = list.iter_mut().find(|w| w.path == wt_a) {
                    wt.path = wt_a_renamed.clone();
                }
            }
            core.rename_pr_watch_worktree(&wt_a, &wt_a_renamed, cx);
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("notice-autofix-go-worktree").is_some(),
            "Go to Worktree must remain available after worktree rename"
        );

        // F6: Go to Worktree ignores an agent_id that belongs to a different worktree.
        core.update(cx, |core, _| {
            core.hosted.insert(
                "agent-in-b".into(),
                crate::app_view::agents::Hosted {
                    address: "tb".into(),
                    worktree: wt_b.clone(),
                    kind: "claude".into(),
                    pid: None,
                    state: None,
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: None,
                    created_ms: 100,
                    notify_on_complete: true,
                },
            );
        });
        view.update_in(cx, |app, window, cx| {
            app.focus_pr_watch_target(&wt_a_renamed, Some("agent-in-b"), window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert_eq!(
                app.selected.as_deref(),
                Some(wt_a_renamed.as_str()),
                "must open the watch's own worktree, not another worktree holding agent_id"
            );
        });

        // F3/F4/F7: Unbinding an auto-archive-only watch or stopping an unbound merge-only
        // watch prevents apply_pr_defaults from re-enabling defaults later.
        let pr_archive_only = "https://github.com/o/r/pull/82";
        let pr_merge_only = "https://github.com/o/r/pull/83";
        core.update(cx, |core, cx| {
            core.pr_viewer = Some("me".into());
            core.config.pr_defaults = Some(PrDefaultsConfig {
                auto_fix: Some(true),
                merge_when_ready: Some(true),
                auto_archive: Some(true),
                since: Some("2026-12-04T10:00:00.000Z".into()),
            });
            let w82 = core.pr_watch.entry(pr_archive_only);
            w82.auto_archive = true;
            w82.worktree_path = Some(wt_b.clone());
            core.unbind_pr_watches_for_worktree(&wt_b, cx);

            let w83 = core.pr_watch.entry(pr_merge_only);
            w83.merge_when_ready = true;
            core.stop_watching_pr(pr_merge_only, cx);

            assert!(!core.apply_pr_defaults(
                pr_archive_only,
                &pr(82, "me", "2026-12-05T10:00:00Z"),
                cx
            ));
            assert!(!core.apply_pr_defaults(
                pr_merge_only,
                &pr(83, "me", "2026-12-05T10:00:00Z"),
                cx
            ));
        });
        core.read_with(cx, |core, _| {
            assert!(!core.pr_watch.get(pr_archive_only).is_active());
            assert!(!core.pr_watch.get(pr_merge_only).is_active());
            assert!(!core.pr_watch.get(pr_merge_only).dismissed);
        });

        // F8: Stopping or disabling a suffixed non-canonical stored key never touches
        // the canonical sibling PR entry.
        let canonical = "https://github.com/o/r/pull/84";
        let suffixed = "https://github.com/o/r/pull/84/files";
        core.update(cx, |core, cx| {
            core.pr_watch.entry(canonical).auto_fix = true;
            core.pr_watch.entry(canonical).merge_when_ready = true;
            core.pr_watch.entry(suffixed).auto_fix = true;
            core.pr_watch.entry(suffixed).merge_when_ready = true;

            core.disable_pr_auto_fix(suffixed, cx);
            assert!(core.pr_watch.get(canonical).auto_fix);
            assert!(!core.pr_watch.get(suffixed).auto_fix);
            assert!(core.pr_watch.get(suffixed).merge_when_ready);

            core.stop_watching_pr(suffixed, cx);
            assert!(core.pr_watch.get(canonical).auto_fix);
            assert!(core.pr_watch.get(canonical).merge_when_ready);
            assert!(!core.pr_watch.get(suffixed).is_active());
        });
    }

    #[gpui_kit::test]
    fn remove_repository_cleans_up_pr_watches_and_state_for_its_worktrees(cx: &mut TestAppContext) {
        use super::{OpenPrState, WatchStore};
        use crate::app_view::test_support::git;
        use tempest_core::cloud_worktrees::CloudWorktree;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let repo = core.read_with(cx, |core, _| core.repos[0].clone());
        let other = scratch.repo.parent().unwrap().join("other");
        git(&scratch.repo, &["worktree", "add", "-q", "-b", "other", &other.to_string_lossy()]);
        view.update_in(cx, |app, _, cx| app.refresh_repo_worktrees(repo.id.clone(), cx));
        eventually(cx, "the second worktree is listed", |cx| {
            core.read_with(cx, |core, _| core.worktrees[&repo.id].len() == 2)
        });
        let local_wt = core.read_with(cx, |core, _| {
            core.worktrees[&repo.id]
                .iter()
                .find(|w| w.name == "other")
                .expect("other worktree")
                .path
                .clone()
        });
        let cloud_session = CloudWorktree {
            session_id: "session_01REMOVE".into(),
            repo_path: repo.path.clone(),
            name: "Cloud PR".into(),
            title: None,
            branch: Some("cloud-fix".into()),
            created_at_ms: None,
            unseen: false,
        };
        let cloud_wt = cloud_session.worktree_path();
        let unrelated_wt = scratch._dir.path().join("other-repo-wt").to_string_lossy().into_owned();

        let pr_local = "https://github.com/o/r/pull/62";
        let pr_cloud = "https://github.com/o/r/pull/63";
        let pr_other = "https://github.com/o/other/pull/64";

        core.update(cx, |core, cx| {
            core.cloud_worktrees.sessions.push(cloud_session);

            let local_watch = core.pr_watch.entry(pr_local);
            local_watch.auto_fix = true;
            local_watch.auto_archive = true;
            local_watch.merge_when_ready = true;
            local_watch.worktree_path = Some(local_wt.clone());
            local_watch.agent_id = Some("agent-local-62".into());
            local_watch.record_manual_check_runs(&["head62\0ci".into()]);

            let cloud_watch = core.pr_watch.entry(pr_cloud);
            cloud_watch.auto_fix = true;
            cloud_watch.auto_archive = true;
            cloud_watch.worktree_path = Some(cloud_wt.clone());
            cloud_watch.agent_id = Some("agent-cloud-63".into());

            let other_watch = core.pr_watch.entry(pr_other);
            other_watch.auto_fix = true;
            other_watch.auto_archive = true;
            other_watch.worktree_path = Some(unrelated_wt.clone());
            other_watch.agent_id = Some("agent-other-64".into());

            // Seed ephemeral PR discovery state and an active Auto-fix trouble notice.
            core.panel_prs.insert(local_wt.clone(), vec![pr_local.to_owned()]);
            core.panel_prs.insert(cloud_wt.clone(), vec![pr_cloud.to_owned()]);
            core.discovered_pr_states.insert(
                local_wt.clone(),
                OpenPrState {
                    pr_url: pr_local.to_owned(),
                    bookmark_name: Some("other".into()),
                    linked: false,
                },
            );
            core.discovered_branch_heads.insert(local_wt.clone(), Some("other".into()));
            core.pr_work
                .pr_origin_agent
                .insert(pr_local.to_owned(), (local_wt.clone(), "agent-local-62".into()));
            core.fix_trouble(
                pr_local,
                "Auto-fix for o/r#62 could not reach its agent".into(),
                Some(local_wt.clone()),
                Some("agent-local-62".into()),
                cx,
            );
        });

        view.update_in(cx, |app, window, cx| app.remove_repository(repo.clone(), window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Remove");

        eventually(cx, "repository removed and watches persisted", |cx| {
            let repo_gone = core.read_with(cx, |core, _| core.repos.is_empty());
            if !repo_gone {
                return false;
            }
            let saved = WatchStore::load(scratch.config.join("pr-watch.json"));
            let local_saved = saved.get(pr_local);
            let cloud_saved = saved.get(pr_cloud);
            !local_saved.auto_fix
                && !local_saved.auto_archive
                && local_saved.merge_when_ready
                && local_saved.worktree_path.is_none()
                && local_saved.agent_id.is_none()
                && local_saved.defaults_opted_out
                && !cloud_saved.auto_fix
                && !cloud_saved.auto_archive
                && cloud_saved.worktree_path.is_none()
                && cloud_saved.agent_id.is_none()
                && cloud_saved.defaults_opted_out
        });

        core.read_with(cx, |core, _| {
            let w_local = core.pr_watch.get(pr_local);
            assert!(!w_local.auto_fix);
            assert!(!w_local.auto_archive);
            assert!(w_local.merge_when_ready);
            assert!(w_local.worktree_path.is_none());
            assert!(w_local.agent_id.is_none());
            assert!(w_local.defaults_opted_out);
            assert!(w_local.manually_sent_check_runs.contains("head62\0ci"));

            let w_cloud = core.pr_watch.get(pr_cloud);
            assert!(!w_cloud.auto_fix);
            assert!(!w_cloud.auto_archive);
            assert!(w_cloud.worktree_path.is_none());
            assert!(w_cloud.agent_id.is_none());
            assert!(w_cloud.defaults_opted_out);

            let w_other = core.pr_watch.get(pr_other);
            assert!(w_other.auto_fix);
            assert!(w_other.auto_archive);
            assert_eq!(w_other.worktree_path.as_deref(), Some(unrelated_wt.as_str()));
            assert_eq!(w_other.agent_id.as_deref(), Some("agent-other-64"));

            assert!(!core.panel_prs.contains_key(&local_wt));
            assert!(!core.panel_prs.contains_key(&cloud_wt));
            assert!(!core.discovered_pr_states.contains_key(&local_wt));
            assert!(!core.discovered_branch_heads.contains_key(&local_wt));
            assert!(!core.pr_work.pr_origin_agent.contains_key(pr_local));
            assert!(!core.pr_work.fix_trouble.contains_key(pr_local));
            assert!(core.notice.is_none(), "active Auto-fix notice should be cleared");
        });
    }

    #[gpui_kit::test]
    fn remove_repository_before_pr_watch_loads_replays_watch_unbind(cx: &mut TestAppContext) {
        use super::{Watch, WatchStore};
        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let repo = core.read_with(cx, |core, _| core.repos[0].clone());
        let wt_path = core.read_with(cx, |core, _| core.worktrees[&repo.id][0].path.clone());
        let pr_url = "https://github.com/o/r/pull/65";

        core.update(cx, |core, _| {
            core.pr_work.loaded = false;
            core.pr_watch = WatchStore::empty(scratch.config.join("pr-watch.json"));
        });

        view.update_in(cx, |app, window, cx| app.remove_repository(repo.clone(), window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Remove");
        eventually(cx, "repository removed", |cx| {
            core.read_with(cx, |core, _| core.repos.is_empty())
        });

        core.update(cx, |core, cx| {
            let mut from_disk = WatchStore::empty(scratch.config.join("pr-watch.json"));
            from_disk.prs.insert(
                pr_url.into(),
                Watch {
                    auto_fix: true,
                    auto_archive: true,
                    merge_when_ready: true,
                    worktree_path: Some(wt_path.clone()),
                    agent_id: Some("agent-65".into()),
                    ..Watch::default()
                },
            );
            core.merge_loaded_pr_watch(from_disk, cx);
        });

        eventually(cx, "replayed unbind persisted", |_cx| {
            let saved = WatchStore::load(scratch.config.join("pr-watch.json"));
            let w = saved.get(pr_url);
            !w.auto_fix
                && !w.auto_archive
                && w.merge_when_ready
                && w.worktree_path.is_none()
                && w.agent_id.is_none()
                && w.defaults_opted_out
        });
    }

    #[gpui_kit::test]
    fn remove_repository_preserves_watches_for_worktrees_listed_under_surviving_repo(
        cx: &mut TestAppContext,
    ) {
        use super::WatchStore;
        use crate::app_view::test_support::git;
        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let primary_repo = core.read_with(cx, |core, _| core.repos[0].clone());
        let linked_dir = scratch.repo.parent().unwrap().join("linked-repo");
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "linked", &linked_dir.to_string_lossy()],
        );
        view.update_in(cx, |app, _, cx| app.refresh_repo_worktrees(primary_repo.id.clone(), cx));
        eventually(cx, "primary repo lists linked worktree", |cx| {
            core.read_with(cx, |core, _| core.worktrees[&primary_repo.id].len() == 2)
        });

        // Register the linked worktree itself as a second repository entry so
        // both registrations list the shared worktree paths.
        let (linked_repo, linked_wts) = core.read_with(cx, |core, _| {
            let manager = core.manager.clone().expect("manager");
            let mut manager = manager.lock();
            let added = manager.add_repo(&linked_dir.to_string_lossy()).expect("add linked repo");
            let wts = manager.worktrees(&added.id);
            (added, wts)
        });
        core.update(cx, |core, cx| {
            core.repos.push(linked_repo.clone());
            core.worktrees.insert(linked_repo.id.clone(), linked_wts);
            cx.notify();
        });

        let primary_wt =
            core.read_with(cx, |core, _| core.worktrees[&primary_repo.id][0].path.clone());
        let pr_url = "https://github.com/o/r/pull/66";
        core.update(cx, |core, _| {
            let watch = core.pr_watch.entry(pr_url);
            watch.auto_fix = true;
            watch.auto_archive = true;
            watch.worktree_path = Some(primary_wt.clone());
            watch.agent_id = Some("agent-shared-66".into());
            core.panel_prs.insert(primary_wt.clone(), vec![pr_url.to_owned()]);
        });

        // Removing the linked-worktree repository entry must leave the watch
        // intact because `primary_wt` is still listed under `primary_repo`.
        view.update_in(cx, |app, window, cx| {
            app.remove_repository(linked_repo.clone(), window, cx);
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Remove");
        eventually(cx, "linked repository removed", |cx| {
            core.read_with(cx, |core, _| {
                core.repos.len() == 1 && core.repos[0].id == primary_repo.id
            })
        });

        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr_url);
            assert!(w.auto_fix, "watch on worktree still listed under another repo must remain");
            assert!(w.auto_archive);
            assert_eq!(w.worktree_path.as_deref(), Some(primary_wt.as_str()));
            assert_eq!(w.agent_id.as_deref(), Some("agent-shared-66"));
            assert!(!w.defaults_opted_out);
            assert!(core.panel_prs.contains_key(&primary_wt));
        });

        // Removing the last surviving repository entry now unbinds the watch.
        view.update_in(cx, |app, window, cx| {
            app.remove_repository(primary_repo.clone(), window, cx);
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Remove");
        eventually(cx, "surviving repository removed and watch unbound", |cx| {
            if !core.read_with(cx, |core, _| core.repos.is_empty()) {
                return false;
            }
            let saved = WatchStore::load(scratch.config.join("pr-watch.json"));
            let w = saved.get(pr_url);
            !w.auto_fix
                && !w.auto_archive
                && w.worktree_path.is_none()
                && w.agent_id.is_none()
                && w.defaults_opted_out
        });
    }

    #[gpui_kit::test]
    fn remove_repository_unbinds_watches_for_offline_linked_worktree(cx: &mut TestAppContext) {
        use super::WatchStore;
        use crate::app_view::test_support::git;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let repo = core.read_with(cx, |core, _| core.repos[0].clone());
        let offline_dir = scratch.repo.parent().unwrap().join("offline-linked");
        git(
            &scratch.repo,
            &["worktree", "add", "-q", "-b", "offline-linked", &offline_dir.to_string_lossy()],
        );
        view.update_in(cx, |app, _, cx| app.refresh_repo_worktrees(repo.id.clone(), cx));
        eventually(cx, "linked worktree is listed while online", |cx| {
            core.read_with(cx, |core, _| core.worktrees[&repo.id].len() == 2)
        });
        let offline_wt = core.read_with(cx, |core, _| {
            core.worktrees[&repo.id]
                .iter()
                .find(|w| w.name == "offline-linked")
                .expect("offline-linked worktree")
                .path
                .clone()
        });

        let pr_url = "https://github.com/o/r/pull/67";
        core.update(cx, |core, cx| {
            let watch = core.pr_watch.entry(pr_url);
            watch.auto_fix = true;
            watch.auto_archive = true;
            watch.merge_when_ready = true;
            watch.worktree_path = Some(offline_wt.clone());
            watch.agent_id = Some("agent-offline-67".into());
            core.fix_trouble(
                pr_url,
                "Auto-fix for o/r#67 could not reach its agent".into(),
                Some(offline_wt.clone()),
                Some("agent-offline-67".into()),
                cx,
            );
        });

        // Simulate the linked worktree's volume going offline before the repo
        // is removed, so neither `core.worktrees` nor `manager.worktrees` lists it.
        std::fs::remove_dir_all(&offline_wt).unwrap();
        view.update_in(cx, |app, _, cx| app.refresh_repo_worktrees(repo.id.clone(), cx));
        eventually(cx, "offline worktree drops from active list", |cx| {
            core.read_with(cx, |core, _| core.worktrees[&repo.id].len() == 1)
        });

        view.update_in(cx, |app, window, cx| app.remove_repository(repo.clone(), window, cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("Remove");

        eventually(cx, "repository removed and offline watch unbound", |cx| {
            if !core.read_with(cx, |core, _| core.repos.is_empty()) {
                return false;
            }
            let saved = WatchStore::load(scratch.config.join("pr-watch.json"));
            let w = saved.get(pr_url);
            !w.auto_fix
                && !w.auto_archive
                && w.merge_when_ready
                && w.worktree_path.is_none()
                && w.agent_id.is_none()
                && w.defaults_opted_out
        });

        core.read_with(cx, |core, _| {
            assert!(!core.pr_work.fix_trouble.contains_key(pr_url));
            assert!(core.notice.is_none());
        });
    }

    #[gpui_kit::test]
    fn dismissing_local_notice_preserves_other_windows_auto_fix_and_core_notices(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::Modifiers;
        use std::sync::Arc;

        let (scratch, view1, cx1) = app_on_repo(cx);
        let core = view1.read_with(cx1, |app, _| app.core.clone());
        eventually(cx1, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let worktree = scratch.worktree.clone();
        let pr_url = "https://github.com/o/r/pull/91";
        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });

        // Open a second window sharing the same AppCore.
        view1.update_in(cx1, |app, window, cx| app.run_command("window.new", window, cx));
        eventually(cx1, "second window opens", |cx| {
            core.read_with(cx, |core, _| core.windows.len() == 2)
        });
        let (handle1, handle2) =
            core.read_with(cx1, |core, _| (core.windows[0].handle, core.windows[1].handle));

        // Window 1 has its own local notice when a process-wide Auto-fix error arrives.
        view1.update(cx1, |app, cx| {
            app.notice.set("Local warning in window 1".into());
            cx.notify();
        });
        core.update(cx1, |core, cx| {
            core.pick_post = Some(recorder.clone());
            core.pr_viewer = Some("me".into());
            let watch = core.pr_watch.entry(pr_url);
            watch.auto_fix = true;
            watch.worktree_path = Some(worktree.clone());
            watch.agent_id = None;
            core.act_on_pr(pr_url, &conflicting_pr(91), None, cx);
        });
        cx1.run_until_parked();

        // Window 1 renders only its local notice (no Auto-fix controls).
        assert!(cx1.debug_bounds("notice").is_some());
        assert!(cx1.debug_bounds("notice-autofix-turn-off").is_none());
        assert!(cx1.debug_bounds("notice-dismiss").is_none());

        // Window 2 renders the process-wide Auto-fix notice with its controls.
        {
            let mut cx2 = gpui_kit::VisualTestContext::from_window(handle2, cx);
            cx2.run_until_parked();
            assert!(cx2.debug_bounds("notice").is_none());
            assert!(cx2.debug_bounds("notice-autofix-go-worktree").is_some());
            assert!(cx2.debug_bounds("notice-autofix-view-pr").is_some());
            assert!(cx2.debug_bounds("notice-autofix-turn-off").is_some());
            assert!(cx2.debug_bounds("notice-dismiss").is_some());
        }

        // Clicking Window 1's local notice dismisses only Window 1's local notice;
        // the process-wide Auto-fix notice stays intact and is now revealed in Window 1.
        {
            let mut cx1 = gpui_kit::VisualTestContext::from_window(handle1, cx);
            cx1.run_until_parked();
            let local_notice = cx1.debug_bounds("notice").expect("local notice in window 1");
            cx1.simulate_click(local_notice.center(), Modifiers::default());
            cx1.run_until_parked();

            assert_eq!(view1.read_with(&cx1, |app, _| app.notice.clone_text()), None);
            core.read_with(&cx1, |core, _| {
                assert!(
                    core.notice.as_deref().is_some_and(|n| n.contains("o/r#91")),
                    "expected Auto-fix notice to remain on core, got {:?}",
                    core.notice
                );
                assert!(core.active_notice_action().is_some());
                assert!(core.pr_work.fix_trouble.contains_key(pr_url));
            });
            assert!(cx1.debug_bounds("notice-autofix-go-worktree").is_some());
            assert!(cx1.debug_bounds("notice-autofix-turn-off").is_some());
            assert!(cx1.debug_bounds("notice-dismiss").is_some());
        }

        // Window 2 still shows the Auto-fix notice with its controls.
        {
            let mut cx2 = gpui_kit::VisualTestContext::from_window(handle2, cx);
            cx2.run_until_parked();
            assert!(cx2.debug_bounds("notice-autofix-go-worktree").is_some());
            assert!(cx2.debug_bounds("notice-autofix-turn-off").is_some());
            assert!(cx2.debug_bounds("notice-dismiss").is_some());
        }

        // Conversely, dismissing the Auto-fix notice in Window 2 leaves Window 1's
        // local notice intact.
        {
            let mut cx1 = gpui_kit::VisualTestContext::from_window(handle1, cx);
            view1.update(&mut cx1, |app, cx| {
                app.notice.set("Another local notice".into());
                cx.notify();
            });
            cx1.run_until_parked();
        }
        {
            let mut cx2 = gpui_kit::VisualTestContext::from_window(handle2, cx);
            cx2.run_until_parked();
            let dismiss = cx2.debug_bounds("notice-dismiss").expect("dismiss in window 2");
            cx2.simulate_click(dismiss.center(), Modifiers::default());
            cx2.run_until_parked();
            core.read_with(&cx2, |core, _| {
                assert!(core.notice.is_none());
                assert!(core.active_notice_action().is_none());
            });
            assert!(cx2.debug_bounds("notice-dismiss").is_none());
        }
        {
            let mut cx1 = gpui_kit::VisualTestContext::from_window(handle1, cx);
            cx1.run_until_parked();
            assert_eq!(
                view1.read_with(&cx1, |app, _| app.notice.clone_text()).as_deref(),
                Some("Another local notice")
            );
            assert!(cx1.debug_bounds("notice").is_some());

            // Plain process-wide notice behind a local notice: first click clears only
            // the local notice and reveals the shared one; second click clears the shared one.
            core.update(&mut cx1, |core, cx| {
                core.show_notice("Shared plain notice".into(), cx);
            });
            cx1.run_until_parked();

            let local_notice = cx1.debug_bounds("notice").expect("local notice");
            cx1.simulate_click(local_notice.center(), Modifiers::default());
            cx1.run_until_parked();
            assert_eq!(view1.read_with(&cx1, |app, _| app.notice.clone_text()), None);
            assert_eq!(
                core.read_with(&cx1, |core, _| core.notice.clone_text()).as_deref(),
                Some("Shared plain notice")
            );

            let shared_notice = cx1.debug_bounds("notice").expect("revealed shared notice");
            cx1.simulate_click(shared_notice.center(), Modifiers::default());
            cx1.run_until_parked();
            assert_eq!(core.read_with(&cx1, |core, _| core.notice.clone_text()), None);
            assert!(cx1.debug_bounds("notice").is_none());
        }
    }

    #[gpui_kit::test]
    fn stale_click_does_not_clear_newly_issued_notice_with_identical_text(cx: &mut TestAppContext) {
        use gpui_kit::{Modifiers, MouseButton};

        let (_scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());

        // 1. Local notice (F1): two consecutive warnings with identical text.
        //    Pressing on the first rendered banner, then issuing a new identical
        //    warning before the click finishes (before repaint), must not clear
        //    the newly issued warning.
        let warning = "Select a local Git worktree first.";
        view.update(cx, |app, cx| {
            app.notice.set(warning.to_owned());
            cx.notify();
        });
        cx.run_until_parked();
        let first_bounds = cx.debug_bounds("notice").expect("first local notice rendered");
        cx.simulate_mouse_down(first_bounds.center(), MouseButton::Left, Modifiers::default());

        // Re-issue the identical local notice before mouse-up / repaint.
        view.update(cx, |app, _| {
            app.notice.set(warning.to_owned());
        });
        cx.simulate_mouse_up(first_bounds.center(), MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |app, _| app.notice.clone_text()).as_deref(),
            Some(warning),
            "stale click from first local notice must not clear the newly issued warning"
        );

        // Once repainted, clicking the banner clears the second local notice.
        let second_bounds = cx.debug_bounds("notice").expect("second local notice rendered");
        cx.simulate_click(second_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| app.notice.is_none()));

        // 2. Shared core notice (F2): two consecutive merge notices with identical
        //    text (e.g. acme/api#42 followed by acme/web#42). A stale click from the
        //    first rendered banner must not clear the second notice.
        let merge_msg = "Merging #42: its checks pass…";
        core.update(cx, |core, cx| {
            core.notice.set(merge_msg.to_owned());
            cx.notify();
        });
        cx.run_until_parked();
        let first_core_bounds = cx.debug_bounds("notice").expect("first core notice rendered");
        cx.simulate_mouse_down(first_core_bounds.center(), MouseButton::Left, Modifiers::default());

        // Re-issue the identical shared notice before mouse-up / repaint.
        core.update(cx, |core, _| {
            core.notice.set(merge_msg.to_owned());
        });
        cx.simulate_mouse_up(first_core_bounds.center(), MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            core.read_with(cx, |core, _| core.notice.clone_text()).as_deref(),
            Some(merge_msg),
            "stale click from first merge notice must not clear the second repository's notice"
        );

        // Once repainted, clicking the banner clears the second shared notice.
        let second_core_bounds = cx.debug_bounds("notice").expect("second core notice rendered");
        cx.simulate_click(second_core_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(core.read_with(cx, |core, _| core.notice.is_none()));
    }

    struct OutcomeAgentPost {
        calls: std::sync::atomic::AtomicUsize,
        result: Result<(), String>,
    }

    impl crate::app_view::browser::AgentPost for OutcomeAgentPost {
        fn post(
            &self,
            _agent_id: &str,
            _label: &str,
            _message: &str,
            _submit: bool,
        ) -> Result<(), String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.result.clone()
        }
    }

    #[gpui_kit::test]
    fn late_autofix_delivery_after_pr_closes_suppresses_notices_while_keeping_sent_receipts(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let failing_pr = |number: u64| {
            let url = format!("https://github.com/o/r/pull/{number}");
            review::parse_detail(
                &serde_json::json!({
                    "number": number,
                    "title": format!("PR #{number}"),
                    "state": "OPEN",
                    "author": { "login": "me" },
                    "createdAt": "2026-12-07T10:05:00Z",
                    "url": url,
                    "headRefOid": format!("{number:040x}"),
                    "headRefName": format!("feat-{number}"),
                    "baseRefName": "main",
                    "mergeable": "MERGEABLE",
                    "statusCheckRollup": [{
                        "__typename": "CheckRun",
                        "name": "build",
                        "status": "COMPLETED",
                        "conclusion": "FAILURE",
                        "detailsUrl": format!("https://github.com/o/r/actions/runs/{number}/job/1")
                    }]
                })
                .to_string(),
                "o",
                "r",
            )
            .unwrap()
        };
        let done_pr = |number: u64, state: &str| {
            let url = format!("https://github.com/o/r/pull/{number}");
            review::parse_detail(
                &serde_json::json!({
                    "number": number,
                    "title": format!("PR #{number}"),
                    "state": state,
                    "author": { "login": "me" },
                    "createdAt": "2026-12-07T10:05:00Z",
                    "url": url,
                    "headRefOid": format!("{number:040x}"),
                    "headRefName": format!("feat-{number}"),
                    "baseRefName": "main",
                })
                .to_string(),
                "o",
                "r",
            )
            .unwrap()
        };

        let worktree = scratch.worktree.clone();

        // 1. Auto-archive off: PR closes while an Auto-fix send is in flight, then the
        //    send fails. Even though `Watch::finish()` leaves `auto_fix == true`, the late
        //    callback must not restore `fix_trouble` or an actionable Auto-fix notice.
        let pr42 = "https://github.com/o/r/pull/42";
        let fail_post = Arc::new(OutcomeAgentPost {
            calls: AtomicUsize::new(0),
            result: Err("agent is not running".into()),
        });
        core.update(cx, |core, cx| {
            core.pick_post = Some(fail_post.clone());
            core.pr_viewer = Some("me".into());
            let watch = core.pr_watch.entry(pr42);
            watch.auto_fix = true;
            watch.auto_archive = false;
            watch.worktree_path = Some(worktree.clone());
            watch.agent_id = Some("agent-42".into());
            core.fix_trouble(
                pr42,
                "Auto-fix for o/r#42 is waiting because its agent is paused at a prompt.".into(),
                Some(worktree.clone()),
                Some("agent-42".into()),
                cx,
            );
            core.act_on_pr(pr42, &failing_pr(42), None, cx);
            assert!(core.pr_work.telling.contains_key(pr42));
            assert!(!core.pr_checks_sending.is_empty());

            // Poll observes PR #42 closed before the in-flight send finishes.
            core.act_on_pr(pr42, &done_pr(42, "CLOSED"), None, cx);
            assert!(core.pr_watch.get(pr42).finished);
            assert!(core.pr_watch.get(pr42).auto_fix);
            assert!(core.notice.is_none());
            assert!(!core.pr_work.fix_trouble.contains_key(pr42));
        });
        eventually(cx, "late failed send for closed PR #42 finished", |cx| {
            fail_post.calls.load(Ordering::SeqCst) == 1
                && core.read_with(cx, |core, _| core.pr_checks_sending.is_empty())
        });
        core.read_with(cx, |core, _| {
            assert!(
                core.notice.is_none(),
                "late send error must not restore a notice after PR #42 closed: {:?}",
                core.notice
            );
            assert!(core.active_notice_action().is_none());
            assert!(!core.pr_work.fix_trouble.contains_key(pr42));
            assert!(!core.pr_work.telling.contains_key(pr42));
        });

        // 2. Auto-archive on with archiving deferred (so `watch.finished` is still false):
        //    a late send failure must not overwrite the archive notice or record fix_trouble.
        let wt2 =
            crate::app_view::test_support::add_second_worktree(&scratch, "feat-45", &view, cx);
        let pr45 = "https://github.com/o/r/pull/45";
        let fail_post_45 = Arc::new(OutcomeAgentPost {
            calls: AtomicUsize::new(0),
            result: Err("agent is not running".into()),
        });
        core.update(cx, |core, cx| {
            core.pick_post = Some(fail_post_45.clone());
            core.hosted.insert(
                "busy-agent-45".into(),
                crate::app_view::agents::Hosted {
                    address: "t45".into(),
                    worktree: wt2.clone(),
                    kind: "claude".into(),
                    pid: None,
                    state: Some("working".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: None,
                    created_ms: 1000,
                    notify_on_complete: true,
                },
            );
            let watch = core.pr_watch.entry(pr45);
            watch.auto_fix = true;
            watch.auto_archive = true;
            watch.worktree_path = Some(wt2.clone());
            watch.agent_id = Some("busy-agent-45".into());
            core.act_on_pr(pr45, &failing_pr(45), None, cx);
            assert!(!core.pr_checks_sending.is_empty());

            // PR closes; auto-archive defers because the agent is busy, leaving `finished == false`.
            core.act_on_pr(pr45, &done_pr(45, "CLOSED"), None, cx);
            assert!(!core.pr_watch.get(pr45).finished);
            assert!(
                core.notice.as_deref().is_some_and(|n| n.contains("will be archived later")),
                "expected deferred archive notice, got {:?}",
                core.notice
            );
        });
        eventually(cx, "late failed send for auto-archiving PR #45 finished", |cx| {
            fail_post_45.calls.load(Ordering::SeqCst) == 1
                && core.read_with(cx, |core, _| core.pr_checks_sending.is_empty())
        });
        core.read_with(cx, |core, _| {
            assert!(
                core.notice.as_deref().is_some_and(|n| n.contains("will be archived later")),
                "late send error must not overwrite archive notice: {:?}",
                core.notice
            );
            assert!(core.active_notice_action().is_none());
            assert!(!core.pr_work.fix_trouble.contains_key(pr45));
        });

        // 3. Auto-archive off, late Ok delivery after PR merges: the agent actually
        //    received the failing check during this Auto-fix activation, so its check
        //    receipt is preserved (keeping PR Review's sent badge and duplicate-send
        //    warning accurate), while `handled` stays cleared on the finished watch,
        //    no notice is touched, and check send locks are released.
        let pr46 = "https://github.com/o/r/pull/46";
        let detail46 = failing_pr(46);
        let ok_post = Arc::new(OutcomeAgentPost { calls: AtomicUsize::new(0), result: Ok(()) });
        let feedback46 = tempest_core::pr::watch::Feedback {
            remarks: vec![tempest_core::pr::watch::Remark {
                id: "c-46".into(),
                author: "reviewer".into(),
                author_is_bot: false,
                trusted: true,
                body: "Please fix this".into(),
                created_at: "2026-12-07T10:10:00Z".into(),
                kind: tempest_core::pr::watch::RemarkKind::Comment,
            }],
            ..Default::default()
        };
        core.update(cx, |core, cx| {
            core.pick_post = Some(ok_post.clone());
            core.clear_notice();
            let watch = core.pr_watch.entry(pr46);
            watch.auto_fix = true;
            watch.auto_archive = false;
            watch.worktree_path = Some(worktree.clone());
            watch.agent_id = Some("agent-46".into());
            core.act_on_pr(pr46, &detail46, Some(&feedback46), cx);
            assert!(!core.pr_checks_sending.is_empty());

            core.act_on_pr(pr46, &done_pr(46, "MERGED"), None, cx);
            assert!(core.pr_watch.get(pr46).finished);
        });
        eventually(cx, "late succeeded send for merged PR #46 finished", |cx| {
            ok_post.calls.load(Ordering::SeqCst) == 1
                && core.read_with(cx, |core, _| core.pr_checks_sending.is_empty())
        });
        core.read_with(cx, |core, _| {
            let watch = core.pr_watch.get(pr46);
            assert!(watch.finished);
            assert!(
                watch.was_auto_fix_reported(&detail46.head_ref_oid, &detail46.checks[0]),
                "delivered check receipt must be kept so PR Review retains sent badge & warning"
            );
            assert!(watch.handled.is_empty(), "finished watch must keep `handled` cleared");
            assert!(core.notice.is_none());
            assert!(!core.pr_work.fix_trouble.contains_key(pr46));
        });

        // 4. Direct `finish_pr` or `watch.finish()` while a send is in flight also blocks
        //    late error notices and still releases locks.
        for (number, use_finish_pr) in [(47u64, true), (48u64, false)] {
            let url = format!("https://github.com/o/r/pull/{number}");
            let post = Arc::new(OutcomeAgentPost {
                calls: AtomicUsize::new(0),
                result: Err("agent is not running".into()),
            });
            core.update(cx, |core, cx| {
                core.pick_post = Some(post.clone());
                core.clear_notice();
                let watch = core.pr_watch.entry(&url);
                watch.auto_fix = true;
                watch.worktree_path = Some(worktree.clone());
                watch.agent_id = Some(format!("agent-{number}"));
                core.act_on_pr(&url, &failing_pr(number), None, cx);
                assert!(!core.pr_checks_sending.is_empty());

                if use_finish_pr {
                    core.finish_pr(&url, cx);
                } else {
                    core.pr_watch.entry(&url).finish();
                }
            });
            eventually(cx, "late failed send for finished PR completed", |cx| {
                post.calls.load(Ordering::SeqCst) == 1
                    && core.read_with(cx, |core, _| core.pr_checks_sending.is_empty())
            });
            core.read_with(cx, |core, _| {
                assert!(core.notice.is_none());
                assert!(core.active_notice_action().is_none());
                assert!(!core.pr_work.fix_trouble.contains_key(&url));
            });
        }

        // 5. Turning Auto-fix off while a send is in flight still drops late delivery
        //    receipts because the Auto-fix activation itself changed.
        let pr49 = "https://github.com/o/r/pull/49";
        let detail49 = failing_pr(49);
        let ok_post_49 = Arc::new(OutcomeAgentPost { calls: AtomicUsize::new(0), result: Ok(()) });
        core.update(cx, |core, cx| {
            core.pick_post = Some(ok_post_49.clone());
            let watch = core.pr_watch.entry(pr49);
            watch.auto_fix = true;
            watch.worktree_path = Some(worktree.clone());
            watch.agent_id = Some("agent-49".into());
            core.act_on_pr(pr49, &detail49, None, cx);
            assert!(!core.pr_checks_sending.is_empty());

            core.disable_pr_auto_fix(pr49, cx);
        });
        eventually(cx, "late succeeded send after disabling Auto-fix completed", |cx| {
            ok_post_49.calls.load(Ordering::SeqCst) == 1
                && core.read_with(cx, |core, _| core.pr_checks_sending.is_empty())
        });
        core.read_with(cx, |core, _| {
            let watch = core.pr_watch.get(pr49);
            assert!(!watch.auto_fix);
            assert!(!watch.was_auto_fix_reported(&detail49.head_ref_oid, &detail49.checks[0]));
        });
    }

    #[gpui_kit::test]
    fn auto_merge_informs_session_when_merged_and_coordinates_with_archive(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        let worktree = scratch.worktree.clone();

        // 1. Direct auto-merge (Merge when ready ON, Auto-fix OFF) informs the
        //    session once GitHub confirms the PR is merged, then finishes cleanly.
        let pr101 = "https://github.com/o/r/pull/101";
        let merged_101 = scratch.config.join("merged-101");
        let gh_101 = scratch.config.join("fake-gh-automerge-101");
        write_executable(
            &gh_101,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "api user --jq .login") printf 'me\n' ;;
  "repo view o/r "*) printf '{{"squashMergeAllowed":true}}\n' ;;
  "pr merge 101 "*) printf '1' > '{}'; exit 0 ;;
  "pr view 101 "*)
    if [ -f '{}' ]; then
      printf '{{"number":101,"title":"Auto-merge me","body":"","state":"MERGED","isDraft":false,"author":{{"login":"me"}},"url":"https://github.com/o/r/pull/101","headRefName":"feat/101","headRefOid":"1010101010101010101010101010101010101010","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"UNKNOWN","reviewDecision":null,"statusCheckRollup":[],"labels":[]}}\n'
    else
      printf '{{"number":101,"title":"Auto-merge me","body":"","state":"OPEN","isDraft":false,"author":{{"login":"me"}},"url":"https://github.com/o/r/pull/101","headRefName":"feat/101","headRefOid":"1010101010101010101010101010101010101010","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":null,"statusCheckRollup":[{{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"}}],"labels":[]}}\n'
    fi
    ;;
  *) exit 1 ;;
esac
"#,
                merged_101.display(),
                merged_101.display(),
            ),
        );
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh_101.to_string_lossy().into_owned());
            core.pick_post = Some(recorder.clone());
            core.pr_viewer = Some("me".into());
            let w = core.pr_watch.entry(pr101);
            w.merge_when_ready = true;
            w.auto_fix = false;
            w.auto_archive = false;
            w.worktree_path = Some(worktree.clone());
            w.agent_id = Some("agent-101".into());
            core.poll_pr(pr101.into(), cx);
        });
        eventually(cx, "auto-merged PR #101 informed session and finished", |cx| {
            merged_101.exists()
                && recorder.sent.lock().len() == 1
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr101);
                    w.finished && w.merge_notified && w.auto_merged_head.is_none()
                })
        });
        {
            let sent = recorder.sent.lock();
            assert_eq!(sent[0].0, "agent-101");
            assert_eq!(
                sent[0].1,
                "[Tempest auto-merge] Pull request #101 (https://github.com/o/r/pull/101) has been merged into `main`."
            );
        }
        core.read_with(cx, |core, _| {
            assert!(!core.pr_work.fix_trouble.contains_key(pr101));
        });

        // 2. Merge queue: `gh pr merge` succeeds while PR stays OPEN, then a
        //    later poll confirms MERGED and informs the session once.
        let pr102 = "https://github.com/o/r/pull/102";
        let queued_102 = scratch.config.join("queued-102");
        let confirmed_102 = scratch.config.join("confirmed-102");
        let gh_102 = scratch.config.join("fake-gh-automerge-102");
        write_executable(
            &gh_102,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "api user --jq .login") printf 'me\n' ;;
  "repo view o/r "*) printf '{{"squashMergeAllowed":true}}\n' ;;
  "pr merge 102 "*) printf '1' > '{}'; exit 0 ;;
  "pr view 102 "*)
    if [ -f '{}' ]; then
      printf '{{"number":102,"title":"Queued PR","body":"","state":"MERGED","isDraft":false,"author":{{"login":"me"}},"url":"https://github.com/o/r/pull/102","headRefName":"feat/102","headRefOid":"1020102010201020102010201020102010201020","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"UNKNOWN","reviewDecision":null,"statusCheckRollup":[],"labels":[]}}\n'
    else
      printf '{{"number":102,"title":"Queued PR","body":"","state":"OPEN","isDraft":false,"author":{{"login":"me"}},"url":"https://github.com/o/r/pull/102","headRefName":"feat/102","headRefOid":"1020102010201020102010201020102010201020","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":null,"statusCheckRollup":[{{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"}}],"labels":[]}}\n'
    fi
    ;;
  *) exit 1 ;;
esac
"#,
                queued_102.display(),
                confirmed_102.display(),
            ),
        );
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh_102.to_string_lossy().into_owned());
            let w = core.pr_watch.entry(pr102);
            w.merge_when_ready = true;
            w.worktree_path = Some(worktree.clone());
            w.agent_id = Some("agent-102".into());
            core.poll_pr(pr102.into(), cx);
        });
        eventually(cx, "merge queue request recorded while still open", |cx| {
            queued_102.exists()
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr102);
                    w.auto_merged_head.as_deref()
                        == Some("1020102010201020102010201020102010201020")
                        && !w.merge_notified
                        && !w.finished
                        && !core.pr_work.is_polling(pr102)
                })
        });
        assert_eq!(recorder.sent.lock().len(), 1, "must not notify while still queued/open");

        std::fs::write(&confirmed_102, "1").unwrap();
        core.update(cx, |core, cx| core.poll_pr(pr102.into(), cx));
        eventually(cx, "queued PR #102 notified once merged", |cx| {
            recorder.sent.lock().len() == 2
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr102);
                    w.finished && w.merge_notified && w.auto_merged_head.is_none()
                })
        });
        assert_eq!(recorder.sent.lock()[1].0, "agent-102");
        assert!(recorder.sent.lock()[1].1.contains("Pull request #102"));

        let merged_detail = |number: u64, head_branch: &str, head_oid: &str| {
            let mut detail = pr(number, "me", "2026-12-07T10:05:00Z");
            detail.owner = "o".into();
            detail.repo = "r".into();
            detail.url = format!("https://github.com/o/r/pull/{number}");
            detail.state = review::DetailState::Merged;
            detail.head_ref_name = head_branch.to_owned();
            detail.base_ref_name = "main".into();
            detail.head_ref_oid = head_oid.to_owned();
            detail
        };

        // 3. Manual merge (auto_merged_head is None) does NOT send auto-merge message.
        let pr103 = "https://github.com/o/r/pull/103";
        let merged_103 = merged_detail(103, "main", &head(&worktree));
        core.update(cx, |core, cx| {
            let w = core.pr_watch.entry(pr103);
            w.merge_when_ready = true;
            w.worktree_path = Some(worktree.clone());
            w.agent_id = Some("agent-103".into());
            core.act_on_pr(pr103, &merged_103, None, cx);
        });
        core.read_with(cx, |core, _| {
            assert!(core.pr_watch.get(pr103).finished);
            assert!(!core.pr_watch.get(pr103).merge_notified);
        });
        assert_eq!(recorder.sent.lock().len(), 2, "manual merge must not send auto-merge notice");

        // 4. Auto-merge + auto-archive with a live agent: informs session first
        //    without immediately archiving, then archives on the next poll.
        let wt_arch = add_second_worktree(&scratch, "feat-104", &view, cx);
        let head_104 = head(&wt_arch);
        let pr104 = "https://github.com/o/r/pull/104";
        let detail_104 = merged_detail(104, "feat-104", &head_104);
        core.update(cx, |core, cx| {
            let w = core.pr_watch.entry(pr104);
            w.merge_when_ready = true;
            w.auto_archive = true;
            w.auto_merged_head = Some(head_104.clone());
            w.worktree_path = Some(wt_arch.clone());
            w.agent_id = Some("agent-104".into());
            core.act_on_pr(pr104, &detail_104, None, cx);
        });
        eventually(cx, "PR #104 informed session before archiving", |cx| {
            recorder.sent.lock().len() == 3
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr104);
                    w.merge_notified
                        && !w.finished
                        && !core.pr_work.notifying_merged.contains(pr104)
                })
        });
        assert!(
            std::path::Path::new(&wt_arch).exists(),
            "worktree must not be archived in the same callback as informing the agent"
        );
        // Next poll runs auto-archive now that the agent has been informed and is idle.
        core.update(cx, |core, cx| core.act_on_pr(pr104, &detail_104, None, cx));
        eventually(cx, "PR #104 archived on the poll after notification", |cx| {
            core.read_with(cx, |core, _| core.pr_watch.get(pr104).finished)
                && !std::path::Path::new(&wt_arch).exists()
        });

        // 5. Auto-merge + auto-archive with NO agent: skips notification cleanly
        //    and archives immediately without waiting for another poll.
        let wt_no_agent = add_second_worktree(&scratch, "feat-105", &view, cx);
        let head_105 = head(&wt_no_agent);
        let pr105 = "https://github.com/o/r/pull/105";
        let detail_105 = merged_detail(105, "feat-105", &head_105);
        core.update(cx, |core, cx| {
            let w = core.pr_watch.entry(pr105);
            w.merge_when_ready = true;
            w.auto_archive = true;
            w.auto_merged_head = Some(head_105.clone());
            w.worktree_path = Some(wt_no_agent.clone());
            w.agent_id = None;
            core.act_on_pr(pr105, &detail_105, None, cx);
        });
        eventually(cx, "PR #105 without agent archived immediately", |cx| {
            core.read_with(cx, |core, _| {
                let w = core.pr_watch.get(pr105);
                w.finished && w.merge_notified
            }) && !std::path::Path::new(&wt_no_agent).exists()
        });
        assert_eq!(recorder.sent.lock().len(), 3, "no message sent when no agent exists");

        // 6. Error handling: `agent_needs_input` retries until cleared without
        //    giving up, while transient errors give up cleanly after
        //    MERGE_NOTIFY_TRIES without raising a red Auto-fix notice.
        let pr106 = "https://github.com/o/r/pull/106";
        let detail_106 = merged_detail(106, "main", &head(&worktree));
        let prompt_post = Arc::new(OutcomeAgentPost {
            calls: AtomicUsize::new(0),
            result: Err("agent_needs_input".into()),
        });
        core.update(cx, |core, cx| {
            core.pick_post = Some(prompt_post.clone());
            core.clear_notice();
            let w = core.pr_watch.entry(pr106);
            w.merge_when_ready = true;
            w.auto_merged_head = Some(detail_106.head_ref_oid.clone());
            w.worktree_path = Some(worktree.clone());
            w.agent_id = Some("agent-106".into());
            core.act_on_pr(pr106, &detail_106, None, cx);
        });
        eventually(cx, "agent_needs_input attempt completed", |cx| {
            prompt_post.calls.load(Ordering::SeqCst) == 1
                && core.read_with(cx, |core, _| !core.pr_work.notifying_merged.contains(pr106))
        });
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr106);
            assert!(!w.finished && !w.merge_notified && w.auto_merged_head.is_some());
            assert!(core.notice.is_none());
            assert!(!core.pr_work.fix_trouble.contains_key(pr106));
        });
        // Once the prompt clears, the next poll delivers the merge notification.
        core.update(cx, |core, cx| {
            core.pick_post = Some(recorder.clone());
            core.act_on_pr(pr106, &detail_106, None, cx);
        });
        eventually(cx, "PR #106 delivered once prompt cleared", |cx| {
            recorder.sent.lock().len() == 4
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr106);
                    w.finished && w.merge_notified
                })
        });

        let pr107 = "https://github.com/o/r/pull/107";
        let detail_107 = merged_detail(107, "main", &head(&worktree));
        let transient_post = Arc::new(OutcomeAgentPost {
            calls: AtomicUsize::new(0),
            result: Err("temporary socket error".into()),
        });
        core.update(cx, |core, _| {
            core.pick_post = Some(transient_post.clone());
            core.clear_notice();
            let w = core.pr_watch.entry(pr107);
            w.merge_when_ready = true;
            w.auto_merged_head = Some(detail_107.head_ref_oid.clone());
            w.worktree_path = Some(worktree.clone());
            w.agent_id = Some("agent-107".into());
        });
        for attempt in 1..=super::MERGE_NOTIFY_TRIES {
            core.update(cx, |core, cx| core.act_on_pr(pr107, &detail_107, None, cx));
            eventually(cx, "transient auto-merge notify attempt completed", |cx| {
                transient_post.calls.load(Ordering::SeqCst) == attempt as usize
                    && core.read_with(cx, |core, _| !core.pr_work.notifying_merged.contains(pr107))
            });
        }
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr107);
            assert!(w.finished && w.merge_notified);
            assert!(core.notice.is_none());
            assert!(!core.pr_work.fix_trouble.contains_key(pr107));
        });
    }

    #[gpui_kit::test]
    fn auto_merge_notify_handles_concurrent_poll_pinned_identity_and_stale_origin_fallback(
        cx: &mut TestAppContext,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DeadFirstAgentPost {
            dead_id: String,
            sent: parking_lot::Mutex<Vec<(String, String)>>,
        }

        impl crate::app_view::browser::AgentPost for DeadFirstAgentPost {
            fn post(
                &self,
                id: &str,
                _label: &str,
                text: &str,
                _submit: bool,
            ) -> Result<(), String> {
                if id == self.dead_id {
                    return Err("agent_not_running".into());
                }
                self.sent.lock().push((id.to_owned(), text.to_owned()));
                Ok(())
            }
        }

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let worktree = scratch.worktree.clone();
        let recorder = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });

        // F1: A concurrent MERGED poll while Tempest's `gh pr merge` is in flight
        // must not finish the watch before `auto_merged_head` is recorded, and
        // once `gh pr merge` completes the confirmation poll notifies the session.
        let pr108 = "https://github.com/o/r/pull/108";
        let merged_108_flag = scratch.config.join("merge-108-done");
        let gh_108 = scratch.config.join("fake-gh-automerge-108");
        write_executable(
            &gh_108,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "api user --jq .login") printf 'me\n' ;;
  "repo view o/r "*) printf '{{"squashMergeAllowed":true}}\n' ;;
  "pr merge 108 "*)
    printf '1' > '{}'
    exit 0
    ;;
  "pr view 108 "*)
    printf '{{"number":108,"title":"Concurrent poll","body":"","state":"MERGED","isDraft":false,"author":{{"login":"me"}},"url":"https://github.com/o/r/pull/108","headRefName":"feat/108","headRefOid":"1080108010801080108010801080108010801080","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"UNKNOWN","reviewDecision":null,"statusCheckRollup":[],"labels":[]}}\n'
    ;;
  *) exit 1 ;;
esac
"#,
                merged_108_flag.display(),
            ),
        );
        let mut merged_108 = pr(108, "me", "2026-12-07T10:05:00Z");
        merged_108.owner = "o".into();
        merged_108.repo = "r".into();
        merged_108.url = pr108.into();
        merged_108.state = review::DetailState::Merged;
        merged_108.head_ref_oid = "1080108010801080108010801080108010801080".into();
        let mut open_108 = merged_108.clone();
        open_108.state = review::DetailState::Open;
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh_108.to_string_lossy().into_owned());
            core.pick_post = Some(recorder.clone());
            core.pr_viewer = Some("me".into());
            let w = core.pr_watch.entry(pr108);
            w.merge_when_ready = true;
            w.worktree_path = Some(worktree.clone());
            w.agent_id = Some("agent-108".into());
            core.merge_when_ready(pr108, &open_108, open_108.head_ref_oid.clone(), cx);
            // Simulate a concurrent MERGED poll arriving while `gh pr merge` is in flight.
            core.pr_work.merging.insert(pr108.into());
            core.act_on_pr(pr108, &merged_108, None, cx);
            assert!(
                !core.pr_watch.get(pr108).finished,
                "concurrent MERGED poll must not finish watch while Tempest merge is in flight"
            );
        });
        eventually(cx, "PR #108 informed session after in-flight merge completed", |cx| {
            merged_108_flag.exists()
                && recorder.sent.lock().len() == 1
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr108);
                    w.finished && w.merge_notified && !core.pr_work.merging.contains(pr108)
                })
        });
        assert_eq!(recorder.sent.lock()[0].0, "agent-108");

        // F2 & F3: `pin_hosted_target` pins full terminal identity and rejects
        // terminals in a different worktree or remote terminals without machine identity.
        core.update(cx, |core, _| {
            core.hosted.insert(
                "pinned-local".into(),
                crate::app_view::agents::Hosted {
                    address: "t-local".into(),
                    worktree: worktree.clone(),
                    kind: "claude".into(),
                    pid: None,
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: Some("inst-1".into()),
                    created_ms: 42_000,
                    notify_on_complete: true,
                },
            );
            core.hosted.insert(
                "pinned-remote".into(),
                crate::app_view::agents::Hosted {
                    address: "box/t-rem".into(),
                    worktree: "ssh://box/repo".into(),
                    kind: "codex".into(),
                    pid: None,
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: Some("inst-r".into()),
                    created_ms: 55_000,
                    notify_on_complete: true,
                },
            );
            let pinned = core.pin_hosted_target("pinned-local", Some(&worktree)).unwrap();
            assert_eq!(pinned.expected_address.as_deref(), Some("t-local"));
            assert_eq!(pinned.expected_worktree.as_deref(), Some(worktree.as_str()));
            assert_eq!(pinned.expected_kind.as_deref(), Some("claude"));
            assert_eq!(pinned.expected_instance.as_deref(), Some("inst-1"));
            assert_eq!(pinned.expected_created_ms, Some(42_000));
            assert!(core.pin_hosted_target("pinned-local", Some("/other/worktree")).is_none());
            // Remote terminal without connected machine identity is refused.
            assert!(core.pin_hosted_target("pinned-remote", Some("ssh://box/repo")).is_none());
        });

        // F4: Stale originating agent A in `self.hosted` fails with
        // `agent_not_running` while live agent B is in the same worktree: fallback
        // skips A and delivers to B on the next poll even before `self.hosted` drops A.
        let pr109 = "https://github.com/o/r/pull/109";
        let wt109 = scratch._dir.path().join("wt-109").to_string_lossy().into_owned();
        let mut detail_109 = pr(109, "me", "2026-12-07T10:05:00Z");
        detail_109.owner = "o".into();
        detail_109.repo = "r".into();
        detail_109.url = pr109.into();
        detail_109.state = review::DetailState::Merged;
        detail_109.head_ref_oid = "1090109010901090109010901090109010901090".into();
        let fallback_post = Arc::new(DeadFirstAgentPost {
            dead_id: "origin-dead-a".into(),
            sent: parking_lot::Mutex::new(Vec::new()),
        });
        let seen_first_fail = Arc::new(AtomicBool::new(false));
        core.update(cx, |core, cx| {
            core.pick_post = Some(fallback_post.clone());
            core.hosted.insert(
                "origin-dead-a".into(),
                crate::app_view::agents::Hosted {
                    address: "t-a".into(),
                    worktree: wt109.clone(),
                    kind: "claude".into(),
                    pid: None,
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: Some("inst-a".into()),
                    created_ms: 1000,
                    notify_on_complete: true,
                },
            );
            core.hosted.insert(
                "live-replacement-b".into(),
                crate::app_view::agents::Hosted {
                    address: "t-b".into(),
                    worktree: wt109.clone(),
                    kind: "codex".into(),
                    pid: None,
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: Some("inst-b".into()),
                    created_ms: 2000,
                    notify_on_complete: true,
                },
            );
            core.pr_work
                .pr_origin_agent
                .insert(pr109.into(), (wt109.clone(), "origin-dead-a".into()));
            let w = core.pr_watch.entry(pr109);
            w.merge_when_ready = true;
            w.auto_merged_head = Some(detail_109.head_ref_oid.clone());
            w.worktree_path = Some(wt109.clone());
            w.agent_id = Some("origin-dead-a".into());
            core.act_on_pr(pr109, &detail_109, None, cx);
        });
        eventually(cx, "first delivery to stale origin-dead-a failed and stayed pending", |cx| {
            core.read_with(cx, |core, _| {
                let done = !core.pr_work.notifying_merged.contains(pr109)
                    && core
                        .pr_work
                        .merge_notify_dead_agents
                        .get(pr109)
                        .is_some_and(|set| set.contains("origin-dead-a"));
                if done {
                    seen_first_fail.store(true, Ordering::SeqCst);
                }
                done
            })
        });
        assert!(seen_first_fail.load(Ordering::SeqCst));
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr109);
            assert!(
                !w.finished && !w.merge_notified && w.agent_id.is_none(),
                "must stay pending for live replacement B even while A is still in self.hosted"
            );
        });
        // Next poll delivers to live-replacement-b even though origin-dead-a is still in `hosted`.
        core.update(cx, |core, cx| core.act_on_pr(pr109, &detail_109, None, cx));
        eventually(cx, "fallback delivered to live-replacement-b and finished", |cx| {
            fallback_post.sent.lock().len() == 1
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr109);
                    w.finished && w.merge_notified
                })
        });
        assert_eq!(fallback_post.sent.lock()[0].0, "live-replacement-b");
        assert!(fallback_post.sent.lock()[0].1.contains("Pull request #109"));

        // If a watch finishes during merge-method lookup while `merge_when_ready`
        // is still true, cancellation clears only its own "Merging #..." notice
        // (by NoticeId) and preserves another repo's identical notice.
        let pr110a = "https://github.com/o/r/pull/110";
        let merged_110_flag = scratch.config.join("merge-110-ran");
        let gh_110 = scratch.config.join("fake-gh-automerge-110");
        write_executable(
            &gh_110,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "repo view o/r "*) printf '{{"squashMergeAllowed":true}}\n' ;;
  "pr merge 110 "*) printf '1' > '{}'; exit 0 ;;
  *) exit 1 ;;
esac
"#,
                merged_110_flag.display(),
            ),
        );
        let mut detail_110a = pr(110, "me", "2026-12-07T10:05:00Z");
        detail_110a.owner = "o".into();
        detail_110a.repo = "r".into();
        detail_110a.url = pr110a.into();
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh_110.to_string_lossy().into_owned());
            let w = core.pr_watch.entry(pr110a);
            w.merge_when_ready = true;
            core.merge_when_ready(pr110a, &detail_110a, "a".repeat(40), cx);
            assert!(
                core.notice.as_deref().is_some_and(|n| n.starts_with("Merging #110:")),
                "expected Merging notice, got {:?}",
                core.notice
            );
            // Finish the watch before merge-method lookup completes.
            core.pr_watch.entry(pr110a).finish();
        });
        eventually(cx, "cancelled merge cleared its own stale Merging notice", |cx| {
            core.read_with(cx, |core, _| core.notice.is_none())
        });
        assert!(!merged_110_flag.exists(), "finished watch must not invoke gh pr merge");

        // Now verify a second repo's identical "Merging #110: its checks pass…"
        // notice is NOT cleared when pr110a's merge lookup is cancelled.
        let other_notice_id = core.update(cx, |core, cx| {
            let w = core.pr_watch.entry(pr110a);
            w.finished = false;
            w.merge_when_ready = true;
            core.merge_when_ready(pr110a, &detail_110a, "a".repeat(40), cx);
            core.pr_watch.entry(pr110a).finish();
            // Another repo sets an identical notice with a newer NoticeId.
            core.notice.set("Merging #110: its checks pass…".into());
            core.notice.current().map(|(_, id)| id).unwrap()
        });
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            assert_eq!(
                core.notice.current().map(|(_, id)| id),
                Some(other_notice_id),
                "cancelling one repo's merge must not clear another repo's newer identical notice"
            );
        });
    }

    #[gpui_kit::test]
    fn auto_merge_notify_supports_local_pty_mode_inbox_dedup_and_cancellation(
        cx: &mut TestAppContext,
    ) {
        use crate::app_view::test_support::terminal_view_with_backend;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tempest_core::pane::{Pane, PaneNode, PaneTab};
        use tempest_core::pr::watch::WatchStore;
        use tempest_core::types::PaneTabKind;

        struct RecordingBackend {
            writes: Arc<parking_lot::Mutex<Vec<u8>>>,
            fail_writes: Arc<AtomicBool>,
        }

        impl tempest_term::Backend for RecordingBackend {
            fn write(&self, bytes: &[u8]) {
                let _ = self.try_write(bytes);
            }
            fn try_write(&self, bytes: &[u8]) -> std::io::Result<()> {
                if self.fail_writes.load(Ordering::SeqCst) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "simulated broken local PTY",
                    ));
                }
                self.writes.lock().extend_from_slice(bytes);
                Ok(())
            }
            fn resize(&self, _size: tempest_term::TermSize) {}
            fn release(&self) {}
        }

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        // 1. Local PTY mode (`host == None`, `pick_post == None`):
        //    - skips plain shell tabs and exited local agent PTYs
        //    - refuses to type into a local agent paused at an interactive prompt
        //      (OSC 7501 `state=blocked`), retrying once it leaves `blocked`
        //    - detects write failures on a dying local PTY and falls back to a
        //      surviving live local agent PTY
        //    - strips C1 escape sequences and defers auto-archive until next poll
        let wt_local = add_second_worktree(&scratch, "feat-111", &view, cx);
        let head_111 = head(&wt_local);
        let pr111 = "https://github.com/o/r/pull/111";
        let mut detail_111 = pr(111, "me", "2026-12-07T10:05:00Z");
        detail_111.owner = "o".into();
        detail_111.repo = "r".into();
        detail_111.url = pr111.into();
        detail_111.state = review::DetailState::Merged;
        detail_111.head_ref_name = "feat-111".into();
        detail_111.base_ref_name = "main".into();
        detail_111.head_ref_oid = head_111.clone();

        let shell_writes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let exited_writes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let broken_writes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let broken_flag = Arc::new(AtomicBool::new(true));
        let live_writes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut exited_feeder_holder = None;
        let mut live_feeder_holder = None;

        core.update(cx, |core, cx| {
            assert!(core.host.is_none());
            assert!(core.pick_post.is_none());

            let (shell_tv, _shell_feeder) = terminal_view_with_backend(
                Box::new(RecordingBackend {
                    writes: shell_writes.clone(),
                    fail_writes: Arc::new(AtomicBool::new(false)),
                }),
                cx,
            );
            let (exited_tv, exited_feeder) = terminal_view_with_backend(
                Box::new(RecordingBackend {
                    writes: exited_writes.clone(),
                    fail_writes: Arc::new(AtomicBool::new(false)),
                }),
                cx,
            );
            exited_feeder.exited(Some(0));
            exited_feeder_holder = Some(exited_feeder);

            let (broken_tv, _broken_feeder) = terminal_view_with_backend(
                Box::new(RecordingBackend {
                    writes: broken_writes.clone(),
                    fail_writes: broken_flag.clone(),
                }),
                cx,
            );

            let (live_tv, live_feeder) = terminal_view_with_backend(
                Box::new(RecordingBackend {
                    writes: live_writes.clone(),
                    fail_writes: Arc::new(AtomicBool::new(false)),
                }),
                cx,
            );
            // Put the surviving live local agent in `blocked` state (waiting at a prompt).
            live_feeder.feed(b"\x1b]7501;state=blocked:kind=permission:app=codex\x1b\\");
            live_feeder_holder = Some(live_feeder);

            let mut shell_tab = PaneTab::new(PaneTabKind::Shell, "Shell");
            shell_tab.terminal_id = Some("local-shell-111".into());
            let mut exited_tab = PaneTab::new(PaneTabKind::Claude, "Claude 1");
            exited_tab.terminal_id = Some("local-agent-exited-111".into());
            let mut broken_tab = PaneTab::new(PaneTabKind::Claude, "Claude 2");
            broken_tab.terminal_id = Some("local-agent-broken-111".into());
            let mut live_tab = PaneTab::new(PaneTabKind::Codex, "Codex 3");
            live_tab.terminal_id = Some("local-agent-live-111".into());

            let selected_tab_id = Some(live_tab.id.clone());
            core.trees.insert(
                wt_local.clone(),
                PaneNode::Leaf(Pane {
                    id: "pane-111".into(),
                    tabs: vec![shell_tab, exited_tab, broken_tab, live_tab],
                    selected_tab_id,
                }),
            );
            core.terminals.insert((wt_local.clone(), "local-shell-111".into()), shell_tv);
            core.terminals.insert((wt_local.clone(), "local-agent-exited-111".into()), exited_tv);
            core.terminals.insert((wt_local.clone(), "local-agent-broken-111".into()), broken_tv);
            core.terminals.insert((wt_local.clone(), "local-agent-live-111".into()), live_tv);
        });
        eventually(cx, "exited local PTY marked exited", |cx| {
            core.read_with(cx, |core, cx| {
                core.terminals
                    .get(&(wt_local.clone(), "local-agent-exited-111".into()))
                    .is_some_and(|tv| tv.read(cx).exit_code().is_some())
            })
        });
        drop(exited_feeder_holder);

        // First poll skips exited agent, tries `local-agent-broken-111`, sees write
        // error (`BrokenPipe`), marks it dead, and stays pending for surviving live agent.
        core.update(cx, |core, cx| {
            let w = core.pr_watch.entry(pr111);
            w.merge_when_ready = true;
            w.auto_archive = true;
            w.auto_merged_head = Some(head_111.clone());
            w.worktree_path = Some(wt_local.clone());
            w.agent_id = Some("local-agent-exited-111".into());
            core.act_on_pr(pr111, &detail_111, None, cx);
        });
        eventually(cx, "broken local PTY write failed over instead of marking delivered", |cx| {
            core.read_with(cx, |core, _| {
                !core.pr_work.notifying_merged.contains(pr111)
                    && core
                        .pr_work
                        .merge_notify_dead_agents
                        .get(pr111)
                        .is_some_and(|s| s.contains("local-agent-broken-111"))
                    && !core.pr_watch.get(pr111).merge_notified
            })
        });

        // Second poll picks `local-agent-live-111`, sees OSC 7501 `state=blocked`,
        // refuses to type into the prompt, and rolls back to retry later.
        core.update(cx, |core, cx| core.act_on_pr(pr111, &detail_111, None, cx));
        eventually(cx, "blocked local PTY deferred without typing", |cx| {
            core.read_with(cx, |core, _| {
                !core.pr_work.notifying_merged.contains(pr111)
                    && !core.pr_watch.get(pr111).merge_notified
                    && core.pr_watch.get(pr111).auto_merged_head.as_deref()
                        == Some(head_111.as_str())
            })
        });
        assert!(live_writes.lock().is_empty(), "must not type into a blocked local PTY prompt");

        // Once the prompt clears (`state=idle`), the next poll delivers the message.
        live_feeder_holder.as_ref().unwrap().feed(b"\x1b]7501;state=idle:app=codex\x1b\\");
        core.update(cx, |core, cx| core.act_on_pr(pr111, &detail_111, None, cx));
        eventually(
            cx,
            "local PTY live agent received merge message without immediate archive",
            |cx| {
                !live_writes.lock().is_empty()
                    && core.read_with(cx, |core, _| {
                        let w = core.pr_watch.get(pr111);
                        w.merge_notified
                            && !w.finished
                            && !core.pr_work.notifying_merged.contains(pr111)
                    })
            },
        );
        assert!(
            std::path::Path::new(&wt_local).exists(),
            "worktree must not be archived immediately after informing local PTY agent"
        );
        // Local agent begins post-merge work (OSC 7501 `state=working`):
        // auto-archive must recognize it as busy and defer archiving.
        live_feeder_holder.as_ref().unwrap().feed(b"\x1b]7501;state=working:app=codex\x1b\\");
        core.update(cx, |core, cx| core.act_on_pr(pr111, &detail_111, None, cx));
        core.read_with(cx, |core, _| {
            assert!(!core.pr_watch.get(pr111).finished);
            assert!(
                core.notice.as_deref().is_some_and(|n| n.contains("an agent in it is busy")),
                "expected busy local agent archive deferral, got {:?}",
                core.notice
            );
        });
        assert!(
            std::path::Path::new(&wt_local).exists(),
            "worktree must not be archived while local PTY agent reports working"
        );
        // Once the local agent finishes (`state=idle`), the next poll archives cleanly.
        live_feeder_holder.as_ref().unwrap().feed(b"\x1b]7501;state=idle:app=codex\x1b\\");
        drop(live_feeder_holder);
        core.update(cx, |core, cx| core.act_on_pr(pr111, &detail_111, None, cx));
        eventually(cx, "local PTY worktree archived once agent returned to idle", |cx| {
            core.read_with(cx, |core, _| core.pr_watch.get(pr111).finished)
                && !std::path::Path::new(&wt_local).exists()
        });

        // 2. Crash-safe idempotent delivery:
        //    - Crash before send: `auto_merged_head` remains pending on disk
        //      until delivery succeeds, and an unrelated inbox scope (different
        //      `instance`) or agent-sent inbox entry does not suppress delivery.
        //    - Crash after send & inbox append, before `pr-watch.json` saved:
        //      exact scoped inbox already contains the delivered message, so
        //      restart marks `merge_notified` without sending a duplicate.
        let pr112 = "https://github.com/o/r/pull/112";
        let worktree = scratch.worktree.clone();
        let head_112 = head(&worktree);
        let mut detail_112 = pr(112, "me", "2026-12-07T10:05:00Z");
        detail_112.owner = "o".into();
        detail_112.repo = "r".into();
        detail_112.url = pr112.into();
        detail_112.state = review::DetailState::Merged;
        detail_112.base_ref_name = "main".into();
        detail_112.head_ref_oid = head_112.clone();

        let paths = core.read_with(cx, |c, _| c.paths.clone());
        let watch_path = WatchStore::file(&paths);
        let expected_msg = tempest_core::pr::watch::format_auto_merged_message(&detail_112);

        // 2a. Mismatched instance scope and agent-originated message must NOT
        //     suppress delivery (covers crash-before-send restart).
        let pr112a = "https://github.com/o/r/pull/1120";
        let mut detail_112a = detail_112.clone();
        detail_112a.number = 1120;
        detail_112a.url = pr112a.into();
        let expected_msg_112a = tempest_core::pr::watch::format_auto_merged_message(&detail_112a);
        let rec_112a = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        core.update(cx, |core, cx| {
            core.pick_post = Some(rec_112a.clone());
            core.hosted.insert(
                "agent-112a".into(),
                crate::app_view::agents::Hosted {
                    address: "t-112a".into(),
                    worktree: worktree.clone(),
                    kind: "claude".into(),
                    pid: None,
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: Some("inst-current".into()),
                    created_ms: 12_345,
                    notify_on_complete: true,
                },
            );
            // Record in a DIFFERENT instance scope: must not suppress current instance.
            let old_scope = tempest_control::InboxScope {
                agent_id: "agent-112a",
                worktree: &worktree,
                address: "t-112a",
                machine_id: None,
                instance: Some("inst-previous"),
                created_ms: 12_345,
            };
            tempest_control::append_inbox(
                &paths,
                &tempest_control::scoped_inbox_key(&old_scope),
                &tempest_control::types::InboxMessage {
                    id: "msg-old-inst".into(),
                    from_agent_id: None,
                    from_kind: None,
                    from_worktree_name: None,
                    text: expected_msg_112a.clone(),
                    received_at: "2026-12-07T10:10:00Z".into(),
                    status: tempest_control::types::InboxStatus::Delivered,
                    delivery_method: tempest_control::types::Delivery::Immediate,
                    delivered_at: Some("2026-12-07T10:10:00Z".into()),
                },
            )
            .unwrap();
            // Record from another agent (`from_agent_id: Some(...)`) in the current scope:
            // must not suppress Tempest's system merge notice.
            let cur_scope = tempest_control::InboxScope {
                agent_id: "agent-112a",
                worktree: &worktree,
                address: "t-112a",
                machine_id: None,
                instance: Some("inst-current"),
                created_ms: 12_345,
            };
            tempest_control::append_inbox(
                &paths,
                &tempest_control::scoped_inbox_key(&cur_scope),
                &tempest_control::types::InboxMessage {
                    id: "msg-peer".into(),
                    from_agent_id: Some("peer-agent".into()),
                    from_kind: None,
                    from_worktree_name: None,
                    text: expected_msg_112a.clone(),
                    received_at: "2026-12-07T10:10:01Z".into(),
                    status: tempest_control::types::InboxStatus::Delivered,
                    delivery_method: tempest_control::types::Delivery::Immediate,
                    delivered_at: Some("2026-12-07T10:10:01Z".into()),
                },
            )
            .unwrap();

            let w = core.pr_watch.entry(pr112a);
            w.merge_when_ready = true;
            w.auto_merged_head = Some(head_112.clone());
            w.worktree_path = Some(worktree.clone());
            w.agent_id = Some("agent-112a".into());
            core.act_on_pr(pr112a, &detail_112a, None, cx);
        });
        eventually(cx, "crash-before-send delivered despite unrelated inbox entries", |cx| {
            rec_112a.sent.lock().len() == 1
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr112a);
                    !core.pr_work.notifying_merged.contains(pr112a)
                        && !core.pr_work.saving
                        && w.finished
                        && w.merge_notified
                })
        });

        // 2b. Exact scoped inbox already contains the delivered system message:
        //     restart skips duplicate send and persists `merge_notified`.
        let rec_112 = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        core.update(cx, |core, cx| {
            core.pick_post = Some(rec_112.clone());
            core.hosted.insert(
                "agent-112".into(),
                crate::app_view::agents::Hosted {
                    address: "t-112".into(),
                    worktree: worktree.clone(),
                    kind: "claude".into(),
                    pid: None,
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: Some("inst-112".into()),
                    created_ms: 12_345,
                    notify_on_complete: true,
                },
            );
            // Simulate a restart after `Control::send` appended to the scoped
            // inbox, before `pr-watch.json` saved `mergeNotified = true`.
            let scope = tempest_control::InboxScope {
                agent_id: "agent-112",
                worktree: &worktree,
                address: "t-112",
                machine_id: None,
                instance: Some("inst-112"),
                created_ms: 12_345,
            };
            let key = tempest_control::scoped_inbox_key(&scope);
            tempest_control::append_inbox(
                &paths,
                &key,
                &tempest_control::types::InboxMessage {
                    id: "msg-112".into(),
                    from_agent_id: None,
                    from_kind: None,
                    from_worktree_name: None,
                    text: expected_msg.clone(),
                    received_at: "2026-12-07T10:10:00Z".into(),
                    status: tempest_control::types::InboxStatus::Delivered,
                    delivery_method: tempest_control::types::Delivery::Immediate,
                    delivered_at: Some("2026-12-07T10:10:00Z".into()),
                },
            )
            .unwrap();

            let w = core.pr_watch.entry(pr112);
            w.merge_when_ready = true;
            w.auto_merged_head = Some(head_112.clone());
            w.worktree_path = Some(worktree.clone());
            w.agent_id = Some("agent-112".into());
            core.act_on_pr(pr112, &detail_112, None, cx);
        });
        eventually(cx, "restart after inbox append marked notified without resending", |cx| {
            core.read_with(cx, |core, _| {
                let w = core.pr_watch.get(pr112);
                !core.pr_work.notifying_merged.contains(pr112)
                    && !core.pr_work.saving
                    && w.finished
                    && w.merge_notified
            })
        });
        assert!(
            rec_112.sent.lock().is_empty(),
            "must not resend when exact message is already in the target's scoped inbox"
        );
        let persisted = WatchStore::load(watch_path.clone()).get(pr112);
        assert!(persisted.merge_notified && persisted.auto_merged_head.is_none());

        // 3. Turning off Merge when ready while a retryable send is in flight
        //    (with Auto-archive still on) must not re-arm `auto_merged_head` or
        //    retry sending, and lets Auto-archive proceed on the next poll.
        let pr113 = "https://github.com/o/r/pull/113";
        let wt_113 = add_second_worktree(&scratch, "feat-113", &view, cx);
        let head_113 = head(&wt_113);
        let mut detail_113 = pr(113, "me", "2026-12-07T10:05:00Z");
        detail_113.owner = "o".into();
        detail_113.repo = "r".into();
        detail_113.url = pr113.into();
        detail_113.state = review::DetailState::Merged;
        detail_113.head_ref_name = "feat-113".into();
        detail_113.base_ref_name = "main".into();
        detail_113.head_ref_oid = head_113.clone();

        let prompt_post = Arc::new(OutcomeAgentPost {
            calls: std::sync::atomic::AtomicUsize::new(0),
            result: Err("agent_needs_input".into()),
        });
        core.update(cx, |core, cx| {
            core.pick_post = Some(prompt_post.clone());
            let w = core.pr_watch.entry(pr113);
            w.merge_when_ready = true;
            w.auto_archive = true;
            w.auto_merged_head = Some(head_113.clone());
            w.worktree_path = Some(wt_113.clone());
            w.agent_id = Some("agent-113".into());
            core.act_on_pr(pr113, &detail_113, None, cx);
        });
        // User turns off Merge when ready via the UI toggle while the send is in flight.
        view.update_in(cx, |app, window, cx| {
            app.set_pr_watch_option(
                pr113,
                crate::session_panel::WatchOption::MergeWhenReady,
                false,
                window,
                cx,
            );
        });
        eventually(cx, "cancelled in-flight notification settled without re-arming", |cx| {
            prompt_post.calls.load(Ordering::SeqCst) == 1
                && core.read_with(cx, |core, _| !core.pr_work.notifying_merged.contains(pr113))
        });
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr113);
            assert!(!w.merge_when_ready && w.auto_merged_head.is_none() && w.auto_archive);
            assert!(!core.pr_work.merge_notify_failures.contains_key(pr113));
            assert!(!core.pr_work.merge_notify_dead_agents.contains_key(pr113));
        });
        // Next poll archives cleanly without retrying the cancelled notification.
        core.update(cx, |core, cx| core.act_on_pr(pr113, &detail_113, None, cx));
        eventually(cx, "PR #113 archived after Merge when ready was turned off", |cx| {
            core.read_with(cx, |core, _| core.pr_watch.get(pr113).finished)
                && !std::path::Path::new(&wt_113).exists()
        });
        assert_eq!(prompt_post.calls.load(Ordering::SeqCst), 1);
    }

    #[gpui_kit::test]
    fn auto_merge_notify_waits_for_hosted_snapshot_and_ssh_host_readiness(cx: &mut TestAppContext) {
        use std::sync::Arc;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let worktree = scratch.worktree.clone();
        let head_114 = head(&worktree);

        // 1. Startup `herdr-core` snapshot not yet ready (`hosted_snapshot_ready == false`):
        //    pending auto-merge must wait instead of marking notified and dropping.
        let pr114 = "https://github.com/o/r/pull/114";
        let mut detail_114 = pr(114, "me", "2026-12-07T10:05:00Z");
        detail_114.owner = "o".into();
        detail_114.repo = "r".into();
        detail_114.url = pr114.into();
        detail_114.state = review::DetailState::Merged;
        detail_114.base_ref_name = "main".into();
        detail_114.head_ref_oid = head_114.clone();

        let rec_114 = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        core.update(cx, |core, cx| {
            core.hosted_snapshot_ready = false;
            core.pick_post = Some(rec_114.clone());
            let w = core.pr_watch.entry(pr114);
            w.merge_when_ready = true;
            w.auto_merged_head = Some(head_114.clone());
            w.worktree_path = Some(worktree.clone());
            w.agent_id = Some("agent-114".into());
            core.act_on_pr(pr114, &detail_114, None, cx);
        });
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr114);
            assert!(!w.finished && !w.merge_notified);
            assert_eq!(w.auto_merged_head.as_deref(), Some(head_114.as_str()));
        });
        assert!(rec_114.sent.lock().is_empty());

        // Once the hosted snapshot arrives, the next poll delivers the notice.
        core.update(cx, |core, cx| {
            core.hosted_snapshot_ready = true;
            core.act_on_pr(pr114, &detail_114, None, cx);
        });
        eventually(cx, "PR #114 delivered once hosted snapshot arrived", |cx| {
            rec_114.sent.lock().len() == 1
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr114);
                    w.finished && w.merge_notified && w.auto_merged_head.is_none()
                })
        });
        assert_eq!(rec_114.sent.lock()[0].0, "agent-114");

        // 2. Remote SSH host folder: wait while the machine is missing,
        //    disconnected, or missing its machine identity; deliver once ready.
        let pr115 = "https://github.com/o/r/pull/115";
        let host_wt = core.update(cx, |core, _| core.host_folders.add("box", "/srv/app").unwrap());
        let head_115 = "1150115011501150115011501150115011501150".to_owned();
        let mut detail_115 = pr(115, "me", "2026-12-07T10:05:00Z");
        detail_115.owner = "o".into();
        detail_115.repo = "r".into();
        detail_115.url = pr115.into();
        detail_115.state = review::DetailState::Merged;
        detail_115.base_ref_name = "main".into();
        detail_115.head_ref_oid = head_115.clone();

        let rec_115 = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        core.update(cx, |core, cx| {
            core.pick_post = Some(rec_115.clone());
            let w = core.pr_watch.entry(pr115);
            w.merge_when_ready = true;
            w.auto_merged_head = Some(head_115.clone());
            w.worktree_path = Some(host_wt.clone());
            w.agent_id = Some("agent-115".into());
            // Machine not listed yet.
            core.act_on_pr(pr115, &detail_115, None, cx);
        });
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr115);
            assert!(!w.finished && !w.merge_notified);
            assert_eq!(w.auto_merged_head.as_deref(), Some(head_115.as_str()));
        });

        // Machine listed as connecting (not yet connected) and then connected
        // without machine identity: still waits without dropping the notice.
        core.update(cx, |core, cx| {
            core.machines.push(tempest_hc::Machine {
                name: "box".into(),
                target: "me@box".into(),
                id: "core-box-1".into(),
                host: "box".into(),
                version: "1".into(),
                state: "connecting".into(),
                why: None,
                via: false,
                temporary: false,
            });
            core.act_on_pr(pr115, &detail_115, None, cx);
        });
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr115);
            assert!(!w.finished && !w.merge_notified);
            assert_eq!(w.auto_merged_head.as_deref(), Some(head_115.as_str()));
        });

        core.update(cx, |core, cx| {
            core.machines[0].state = "connected".into();
            core.machines[0].id.clear();
            core.act_on_pr(pr115, &detail_115, None, cx);
        });
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr115);
            assert!(!w.finished && !w.merge_notified);
            assert_eq!(w.auto_merged_head.as_deref(), Some(head_115.as_str()));
        });
        assert!(rec_115.sent.lock().is_empty());

        // Once the machine is connected with its identity and the remote agent
        // is present in `self.hosted`, the next poll delivers the notification.
        core.update(cx, |core, cx| {
            core.machines[0].id = "core-box-1".into();
            core.hosted.insert(
                "agent-115".into(),
                crate::app_view::agents::Hosted {
                    address: "box/t-115".into(),
                    worktree: host_wt.clone(),
                    kind: "claude".into(),
                    pid: None,
                    state: Some("idle".into()),
                    labelled_at: 0,
                    turn: 0,
                    seen_turn: 0,
                    session: None,
                    instance: Some("inst-115".into()),
                    created_ms: 99_000,
                    notify_on_complete: true,
                },
            );
            core.act_on_pr(pr115, &detail_115, None, cx);
        });
        eventually(cx, "PR #115 delivered once SSH host reconnected with identity", |cx| {
            rec_115.sent.lock().len() == 1
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr115);
                    w.finished && w.merge_notified && w.auto_merged_head.is_none()
                })
        });
        assert_eq!(rec_115.sent.lock()[0].0, "agent-115");

        // 3. A removed/unknown SSH host (neither in host_folders nor machines)
        //    finishes cleanly instead of hanging forever.
        let pr116 = "https://github.com/o/r/pull/116";
        let mut detail_116 = detail_115.clone();
        detail_116.number = 116;
        detail_116.url = pr116.into();
        core.update(cx, |core, cx| {
            core.pick_post = None;
            let w = core.pr_watch.entry(pr116);
            w.merge_when_ready = true;
            w.auto_merged_head = Some(head_115.clone());
            w.worktree_path = Some("ssh://gone-box/srv/app".into());
            core.act_on_pr(pr116, &detail_116, None, cx);
        });
        cx.run_until_parked();
        core.read_with(cx, |core, _| {
            let w = core.pr_watch.get(pr116);
            assert!(w.finished && w.merge_notified && w.auto_merged_head.is_none());
        });
    }

    #[gpui_kit::test]
    fn auto_merge_flushes_pending_head_to_disk_before_polling(cx: &mut TestAppContext) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tempest_core::pr::watch::WatchStore;

        let (scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        eventually(cx, "pr-watch.json read", |cx| {
            core.read_with(cx, |core, _| core.pr_work.loaded)
        });

        let worktree = scratch.worktree.clone();
        let watch_path = core.read_with(cx, |c, _| WatchStore::file(&c.paths));

        // 1. Even when another `save_pr_watch` is already in flight,
        //    `save_pr_watch_flushed` waits until the newer snapshot (carrying
        //    `auto_merged_head`) is durably written to `pr-watch.json`.
        let pr117a = "https://github.com/o/r/pull/1170";
        let head_117a = "117a117a117a117a117a117a117a117a117a117a".to_owned();
        let flushed_ok = Arc::new(AtomicBool::new(false));
        let flushed_seen_on_disk = Arc::new(AtomicBool::new(false));
        let watch_path_check = watch_path.clone();
        let head_check = head_117a.clone();
        let ok_flag = flushed_ok.clone();
        let disk_flag = flushed_seen_on_disk.clone();
        core.update(cx, |core, cx| {
            // Start an unrelated save first so `pr_work.saving` is true.
            core.pr_watch.entry("https://github.com/o/r/pull/1169").auto_archive = true;
            core.save_pr_watch(cx);
            assert!(core.pr_work.saving);
            let w = core.pr_watch.entry(pr117a);
            w.merge_when_ready = true;
            w.auto_merged_head = Some(head_117a.clone());
            let rx = core.save_pr_watch_flushed(cx);
            cx.spawn(async move |_, _| {
                if rx.await == Ok(true) {
                    ok_flag.store(true, Ordering::SeqCst);
                    let on_disk = WatchStore::load(watch_path_check).get(pr117a);
                    if on_disk.auto_merged_head.as_deref() == Some(head_check.as_str()) {
                        disk_flag.store(true, Ordering::SeqCst);
                    }
                }
            })
            .detach();
        });
        eventually(cx, "flushed save wrote auto_merged_head after in-flight save", |_| {
            flushed_ok.load(Ordering::SeqCst)
        });
        assert!(
            flushed_seen_on_disk.load(Ordering::SeqCst),
            "pr-watch.json must already contain auto_merged_head when save_pr_watch_flushed resolves"
        );

        // 2. End-to-end `merge_when_ready`: when the confirmation `gh pr view`
        //    poll runs after `gh pr merge` succeeds, `pr-watch.json` on disk
        //    already contains `autoMergedHead` for the merged commit.
        let pr117 = "https://github.com/o/r/pull/117";
        let head_117 = "1170117011701170117011701170117011701170".to_owned();
        let disk_flag_117 = scratch.config.join("pr117-disk-had-head");
        let gh_117 = scratch.config.join("fake-gh-automerge-117");
        let sh_quote =
            |path: &std::path::Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
        write_executable(
            &gh_117,
            &format!(
                r#"#!/bin/sh
case "$*" in
  "api user --jq .login") printf 'me\n' ;;
  "repo view o/r "*) printf '{{"squashMergeAllowed":true}}\n' ;;
  "pr merge 117 "*) exit 0 ;;
  "pr view 117 "*)
    if grep -q '"autoMergedHead": "{head_117}"' {watch} || grep -q '"autoMergedHead":"{head_117}"' {watch}; then
      printf 'yes' > {flag}
    else
      printf 'no' > {flag}
    fi
    printf '{{"number":117,"title":"Flush test","body":"","state":"MERGED","isDraft":false,"author":{{"login":"me"}},"url":"https://github.com/o/r/pull/117","headRefName":"feat/117","headRefOid":"{head_117}","baseRefName":"main","isCrossRepository":false,"createdAt":"2026-12-07T10:05:00Z","updatedAt":"2026-12-07T10:10:00Z","additions":1,"deletions":0,"changedFiles":1,"mergeable":"UNKNOWN","reviewDecision":null,"statusCheckRollup":[],"labels":[]}}\n'
    ;;
  *) exit 1 ;;
esac
"#,
                head_117 = head_117,
                watch = sh_quote(&watch_path),
                flag = sh_quote(&disk_flag_117),
            ),
        );
        let mut open_117 = pr(117, "me", "2026-12-07T10:05:00Z");
        open_117.owner = "o".into();
        open_117.repo = "r".into();
        open_117.url = pr117.into();
        open_117.state = review::DetailState::Open;
        open_117.head_ref_oid = head_117.clone();

        let rec_117 = Arc::new(RecordingAgentPost { sent: parking_lot::Mutex::new(Vec::new()) });
        core.update(cx, |core, cx| {
            core.config.gh_path = Some(gh_117.to_string_lossy().into_owned());
            core.pick_post = Some(rec_117.clone());
            core.pr_viewer = Some("me".into());
            let w = core.pr_watch.entry(pr117);
            w.merge_when_ready = true;
            w.worktree_path = Some(worktree.clone());
            w.agent_id = Some("agent-117".into());
            core.merge_when_ready(pr117, &open_117, head_117.clone(), cx);
        });
        eventually(cx, "PR #117 confirmed and notified after flushing auto_merged_head", |cx| {
            disk_flag_117.exists()
                && rec_117.sent.lock().len() == 1
                && core.read_with(cx, |core, _| {
                    let w = core.pr_watch.get(pr117);
                    w.finished && w.merge_notified && !core.pr_work.merging.contains(pr117)
                })
        });
        assert_eq!(
            std::fs::read_to_string(&disk_flag_117).unwrap(),
            "yes",
            "pr-watch.json on disk must already contain autoMergedHead before confirmation poll runs"
        );
    }
}
