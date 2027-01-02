//! Automatic ticket pickup from Linear or ptrack: continually watches
//! repositories that have it enabled, in the one tracker each has chosen,
//! claims "Available" tickets up to each repository's concurrency limit
//! (transitioning them to "In Progress" so nothing else picks them up twice),
//! creates worktrees for them, and launches agents to work on them until
//! completion.
//!
//! A ticket is known by its tracker, its ptrack server and its identifier
//! together ([`Ticket`]): each can have a `TEM-9`. One already picked up stays
//! with the tracker it came from, whatever its repository chooses later.
//!
//! A ticket labelled with an operating system is only taken where that runs:
//! here, or on a host ([`super::ticket_hosts`]).
//!
//! Also provides cached loading of teams and workflow states for
//! Repository Settings. All HTTP calls, Git/Jujutsu commands, and agent
//! launches run off the main thread.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::Context;
use tempest_control::service::{Caller, Control};
use tempest_control::types::{ControlError, LaunchAgentParams};
use tempest_core::config::{
    IssueTracker, LinearRepoConfig, Paths, PerTracker, RepoSettings, write_atomic_private_under,
};
use tempest_core::fan_out::reserve_agent_slots;
use tempest_core::host_os::HostOs;
use tempest_core::host_worktrees::{RemoteId, prompt_on_host};
use tempest_core::issue::linear::parse_identifier;
use tempest_core::issue::{
    DownloadedImages, IssueDetail, IssueLinkStore, LinkedIssue, SavedImages,
    auto_pickup_agent_prompt, one_line, one_line_error, unique_issue_names, url_workspace,
};
use tempest_core::pane::{Pane, PaneNode, PaneTab, default_worktree_tab};
use tempest_core::time::now_ms;
use tempest_core::types::{AgentKind, PaneTabKind, VcsType};
use tempest_core::worktree::{
    CreateWorktreeOptions, PreparePolicy, SourceRepo, Worktree, WorktreeManager,
};
use tempest_linear::{
    ClaimOutcome, Error as LinearError, Providers, ReleaseClaimOutcome, TeamWithStates,
};

use super::core::AppCore;
use super::ticket_hosts::{
    AdoptedClone, Found, HostTicketWorktree, KeptOnHost, MadeFrom, MakeProgress, NotMade,
    PendingHostClone, PendingWorktree, PendingWorktreeOutcome, TicketHosts, TicketTarget,
    adopt_pending_clone_with, discard_pending_worktree_with, host_env, is_on_host, listed_errors,
    runs_here,
};

/// How often the loop checks whether any repository is due for a Linear poll.
const TICK: Duration = Duration::from_secs(5);
/// Minimum interval between automatic polls of the same repository.
const POLL_INTERVAL: Duration = Duration::from_secs(60);
/// How long a ticket that failed is skipped before it is tried again.
const FAILURE_COOLDOWN: Duration = Duration::from_secs(5 * 60);
/// How many errors of one check a notice has in full. Settings has them all.
const ERRORS_IN_NOTICE: usize = 3;

/// One ticket, told apart from others of the same identifier.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Ticket {
    tracker: IssueTracker,
    /// The server it is on, in ptrack. Linear is one place.
    server: Option<String>,
    /// Its identifier, in uppercase.
    id: String,
}

impl Ticket {
    fn new(tracker: IssueTracker, identifier: &str, url: &str) -> Self {
        Self { tracker, server: ticket_server(tracker, url), id: identifier.to_ascii_uppercase() }
    }

    fn linked(link: &LinkedIssue) -> Option<Self> {
        Some(Self::new(link.source.tracker()?, link.identifier.as_ref()?, &link.url))
    }
}

/// The ptrack server in a ticket's address.
fn ticket_server(tracker: IssueTracker, url: &str) -> Option<String> {
    (tracker == IssueTracker::Ptrack).then(|| url_workspace(tracker, url)).flatten()
}

/// Live status of automatic ticket pickup for one repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RepoPickupStatus {
    pub last_checked_ms: Option<u64>,
    /// What ended the last check, if anything did. It can name a ticket, which
    /// is not skipped.
    pub check_error: Option<String>,
    /// The tickets that failed lately, in the order they first did.
    pub skipped: Vec<SkippedTicket>,
    /// All that went wrong in the last check, to tell what is new in the next.
    /// What is shown is [`Self::error_text`].
    last_errors: Vec<String>,
    pub last_picked_up: Option<String>,
    /// Why pickup is holding back although the repository has room, such as
    /// the global limit on active agents being reached. Not an error.
    pub waiting: Option<String>,
    pub active_count: usize,
    pub max_concurrent: usize,
}

/// A ticket pickup could not get to work, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FailedTicket {
    /// Its identifier as the tracker has it, in uppercase (for matching
    /// against linked worktrees and available tickets, never displayed raw).
    pub id: String,
    /// Its identifier as shown to the user, without any tracker key.
    pub shown_id: String,
    pub why: String,
    /// Notice for a host branch kept during rollback, so it is still surfaced
    /// in the banner even if this ticket falls past [`ERRORS_IN_NOTICE`].
    pub kept_branch: Option<String>,
    /// Its worktree, when it has one and only its agent could not be started.
    pub worktree: Option<String>,
    /// Whether it was left available in the tracker, or is again.
    pub available: bool,
    /// Whether its pending launch stays on record to be retried in every check
    /// (rather than being skipped or given up).
    pub retry_each_check: bool,
}

impl FailedTicket {
    fn new(id: String, why: String, available: bool) -> Self {
        Self {
            shown_id: id.clone(),
            id,
            why,
            kept_branch: None,
            worktree: None,
            available,
            retry_each_check: false,
        }
    }

    fn with_kept_branch(&mut self, kept: String) {
        self.why.push('\n');
        self.why.push_str(&kept);
        self.kept_branch = Some(kept);
    }

    /// One that was claimed, and given back but for `rollback_errors`. It is
    /// only available again if its status was `restorable`: one that was
    /// changed and is not known is not put back, which is no error.
    fn given_back(
        id: String,
        tracker: IssueTracker,
        why: String,
        restorable: bool,
        rollback_errors: Vec<String>,
    ) -> Self {
        let available = restorable && rollback_errors.is_empty();
        Self::new(id, append_rollback_errors(tracker, why, rollback_errors), available)
    }

    fn error(&self) -> String {
        format!("{}: {}", one_line(&self.shown_id), self.why)
    }
}

/// Monotonic timestamp that advances while the Mac sleeps when the OS provides
/// a sleep-inclusive clock (`CLOCK_MONOTONIC` on macOS, `CLOCK_BOOTTIME` on
/// Linux). Keeping the fallback clock in its own variant prevents comparing
/// readings from unrelated epochs if a clock read fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CooldownClock {
    Continuous(Duration),
    Uptime(Instant),
}

impl CooldownClock {
    fn now() -> Self {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            #[cfg(target_os = "macos")]
            const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
            #[cfg(target_os = "linux")]
            const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;

            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: `clock_gettime` writes only into `ts`, which is valid.
            if unsafe { libc::clock_gettime(CLOCK, &mut ts) } == 0
                && ts.tv_sec >= 0
                && ts.tv_nsec >= 0
            {
                return Self::Continuous(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32));
            }
        }
        Self::Uptime(Instant::now())
    }

    fn after(self, delay: Duration) -> Self {
        match self {
            Self::Continuous(t) => Self::Continuous(t.saturating_add(delay)),
            Self::Uptime(t) => Self::Uptime(t + delay),
        }
    }

    #[cfg(test)]
    fn before(self, delta: Duration) -> Self {
        match self {
            Self::Continuous(t) => Self::Continuous(t.saturating_sub(delta)),
            Self::Uptime(t) => Self::Uptime(t - delta),
        }
    }

    /// Whether `self` is at or past `deadline`. If one reading fell back to a
    /// different clock source, never compare readings across unrelated epochs.
    fn reached(self, deadline: Self) -> bool {
        match (self, deadline) {
            (Self::Continuous(now), Self::Continuous(due)) => now >= due,
            (Self::Uptime(now), Self::Uptime(due)) => now >= due,
            (Self::Continuous(_), Self::Uptime(due)) => Instant::now() >= due,
            (Self::Uptime(_), Self::Continuous(_)) => false,
        }
    }
}

/// A ticket that failed, for as long as pickup leaves it alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SkippedTicket {
    pub ticket: FailedTicket,
    /// When the skip expires, on [`CooldownClock`].
    pub due_at: CooldownClock,
    /// Whether it was available when it failed, or a check has found it so
    /// since. If a later one does not, it was taken or changed elsewhere.
    /// Otherwise the tracker may not have taken it back.
    pub seen_available: bool,
}

impl SkippedTicket {
    fn is_due(&self, now: CooldownClock) -> bool {
        now.reached(self.due_at)
    }

    /// Whether one of the repository's worktrees, `linked` to tickets by path,
    /// is for this one, other than the one it failed with.
    fn is_begun_in(&self, linked: &[(String, String)]) -> bool {
        let FailedTicket { id, worktree, .. } = &self.ticket;
        linked.iter().any(|(path, linked)| linked == id && worktree.as_ref() != Some(path))
    }
}

impl RepoPickupStatus {
    /// Take note of what went wrong in a check: what ended it, if anything did,
    /// and the tickets that failed, which are skipped from now on. Says whether
    /// any of it is new since the check before. A ticket that is only skipped
    /// has no error in a check, so it is news when it fails again.
    fn note_errors(&mut self, check_error: Option<String>, failed: Vec<FailedTicket>) -> bool {
        let tickets = failed.iter().map(FailedTicket::error);
        let errors: Vec<String> = check_error.iter().cloned().chain(tickets).collect();
        let any_new = errors.iter().any(|error| !self.last_errors.contains(error));
        self.last_errors = errors;
        self.check_error = check_error;
        let due_at = CooldownClock::now().after(FAILURE_COOLDOWN);
        for ticket in failed {
            let seen_available = ticket.available;
            let skipped = SkippedTicket { ticket, due_at, seen_available };
            let same = |had: &&mut SkippedTicket| {
                let (had, new) = (&had.ticket, &skipped.ticket);
                had.id == new.id && had.worktree == new.worktree
            };
            match self.skipped.iter_mut().find(same) {
                Some(had) => *had = skipped,
                None => self.skipped.push(skipped),
            }
        }
        any_new
    }

    /// Skip the tickets `is_over` is true of no longer, and forget why they
    /// were. For skipped or given-up tickets (`!retry_each_check`), also forget
    /// them from `last_errors` so failing again after no check ran in between
    /// is still news; pending launches kept on record (`retry_each_check`) are
    /// retried on every check, so their errors stay in `last_errors`. Says
    /// whether there were any.
    fn stop_skipping(&mut self, is_over: impl Fn(&SkippedTicket) -> bool) -> bool {
        let before = self.skipped.len();
        let mut forgotten = Vec::new();
        self.skipped.retain(|ticket| {
            if is_over(ticket) {
                if !ticket.ticket.retry_each_check {
                    forgotten.push(ticket.ticket.error());
                }
                false
            } else {
                true
            }
        });
        if !forgotten.is_empty() {
            self.last_errors.retain(|error| {
                !forgotten.contains(error)
                    || self.check_error.as_ref() == Some(error)
                    || self.skipped.iter().any(|kept| kept.ticket.error() == *error)
            });
        }
        self.skipped.len() != before
    }

    /// Stop skipping the tickets that were available before and that a check
    /// did not find `available`: they are no longer pickup's to take.
    fn note_available(&mut self, available: &HashSet<String>) {
        self.stop_skipping(|skipped| {
            skipped.seen_available && !available.contains(&skipped.ticket.id)
        });
        for skipped in &mut self.skipped {
            skipped.seen_available |= available.contains(&skipped.ticket.id);
        }
    }

    pub fn has_errors(&self) -> bool {
        self.check_error.is_some() || !self.skipped.is_empty()
    }

    /// What ended the last check, and why each ticket that is skipped is.
    pub fn error_text(&self) -> Option<String> {
        let tickets = self.skipped.iter().map(|skipped| skipped.ticket.error());
        let errors: Vec<String> = self.check_error.iter().cloned().chain(tickets).collect();
        (!errors.is_empty()).then(|| listed_errors(&errors))
    }
}

/// What a notice says of the errors of a check: the first few, and which other
/// tickets failed. `errors` has one for each of `tickets`, in their order,
/// after the one that ended the check if there is one.
fn errors_notice(errors: &[String], tickets: &[String]) -> String {
    let (told, more) = errors.split_at(errors.len().min(ERRORS_IN_NOTICE));
    let told = listed_errors(told);
    if more.is_empty() {
        return told;
    }
    let more = &tickets[tickets.len() - more.len()..];
    format!("{told}\nAlso failed: {}.", more.join(", "))
}

/// Kept-branch warnings for failed tickets whose full error was cut off from
/// the banner by [`ERRORS_IN_NOTICE`], so a preserved branch is never silently
/// hidden behind `Also failed: ...`.
fn overflow_kept_branch_notices(
    tracker: IssueTracker,
    has_check_error: bool,
    failed_issues: &[FailedTicket],
) -> Vec<String> {
    let offset = usize::from(has_check_error);
    failed_issues
        .iter()
        .enumerate()
        .filter(|(idx, _)| idx + offset >= ERRORS_IN_NOTICE)
        .filter_map(|(_, ticket)| {
            ticket
                .kept_branch
                .as_deref()
                .map(|kept| format!("{tracker} issue {}: {kept}", one_line(&ticket.shown_id)))
        })
        .collect()
}

/// Process-wide state for automatic ticket pickup and team/state lookup.
pub(super) struct LinearAutoState {
    /// Unique ID for this Tempest process, written into claim attachments
    /// so competing machines can tell whose claim survived.
    pub instance_id: String,
    /// How long to wait after writing a claim attachment before verifying
    /// it was not overwritten by another Tempest instance.
    pub claim_verify_delay: Duration,
    /// Repository paths with a poll/pickup task currently running off the main thread.
    pub in_flight_repos: HashSet<String>,
    /// Global agent slots reserved by each currently running repository poll so
    /// concurrent repositories never spend the same free global capacity.
    pub in_flight_slots: HashMap<String, usize>,
    /// Per-repository cancellation flag signaled when repository settings change
    /// so an in-flight batch stops before claiming more tickets.
    pub in_flight_cancel: HashMap<String, Arc<AtomicBool>>,
    /// Worktrees whose pending launches have just been marked started on disk
    /// by an in-flight poll and are waiting for that poll to reconcile their
    /// resumed tabs onto the main thread, keyed by repository path.
    pub in_flight_recovered_worktrees: HashMap<String, Arc<parking_lot::Mutex<HashSet<String>>>>,
    /// Tickets currently being claimed by any repository
    /// worker in this Tempest process, preventing overlapping repositories from
    /// picking up the same ticket concurrently.
    pub in_process_claims: Arc<parking_lot::Mutex<HashSet<Ticket>>>,
    /// Last time each repository was polled.
    pub last_poll: HashMap<String, Instant>,
    /// Repositories scheduled to poll on the next tick (e.g. after archive or settings save).
    /// The value is whether to forget prior errors and skipped tickets before checking.
    pub due_now: HashMap<String, bool>,
    /// Per-repository status shown in Settings and the sidebar.
    pub status: HashMap<String, RepoPickupStatus>,
    /// Tickets already picked up when `move_to_in_progress` is off,
    /// shared across repositories and cleared when a ticket is transitioned to Done.
    pub locally_claimed: Arc<parking_lot::Mutex<HashSet<Ticket>>>,
    /// Temporarily pause automatic pickup from a tracker, across all repositories.
    pub paused: PerTracker<bool>,
    /// Shared pause signal read by in-flight workers before each ticket claim:
    /// [`AppCore::auto_pickup_paused`] as it was last told to them.
    pub paused_flag: PerTracker<Arc<AtomicBool>>,
    /// Cached teams and their workflow states for Repository Settings.
    pub teams: PerTracker<Option<Result<Vec<TeamWithStates>, String>>>,
    /// Whether a team/state fetch is currently in flight.
    pub teams_loading: PerTracker<bool>,
    /// Repositories whose durable pending-launch store has been checked at least
    /// once since startup so crashed worktrees recover even at capacity.
    pub recovered_on_startup: HashSet<String>,
    /// Repositories known to still have unlaunched worktrees in
    /// `linear-pending-launches.json` waiting for a retry or agent slot.
    pub has_pending_launches: HashSet<String>,
    /// Whether [`AppCore::list_started_launches`] is at work, and when it last
    /// was.
    pub listing_started: bool,
    pub listed_started: Option<Instant>,
    /// The worktrees it could not list, and why.
    pub unlisted: HashMap<String, String>,
    /// Claim IDs currently being set up or recovered by an in-flight task in
    /// this process, so concurrent tasks never treat an active claim as
    /// interrupted or settle one twice.
    pub in_flight_claim_ids: Arc<parking_lot::Mutex<HashSet<String>>>,
    /// Whether [`AppCore::settle_interrupted_claims`] is at work, and when it
    /// last was.
    pub settling_claims: bool,
    pub settled_claims: Option<Instant>,
    /// Interrupted claims that could not be returned by
    /// [`AppCore::settle_interrupted_claims`], and why (deduplicates notices).
    pub claim_release_errors: HashMap<String, String>,
    /// The launches on record when that was last read, for the numbers shown.
    pub on_record: LaunchesOnRecord,
    /// Repositories with a background `repo-settings.json` save in flight from
    /// the sidebar auto-pickup toggle.
    pub saving_auto_pickup: HashSet<String>,
    /// Latest desired `auto_pickup` value queued while a save is already in
    /// flight for that repository.
    pub pending_auto_pickup_save: HashMap<String, bool>,
}

/// Sidebar toggle state for a repository's automatic ticket pickup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinearAutoToggleState {
    /// Automatic pickup has never been configured for this repository.
    Unconfigured,
    /// Configured, currently turned off for this repository.
    Disabled,
    /// Configured and turned on for this repository.
    Enabled { globally_paused: bool, has_error: bool },
}

impl LinearAutoState {
    /// Schedule `repo_path` to be checked as soon as it can be. Once asked to
    /// forget prior errors, keep that until the check runs.
    pub fn queue_due_now(&mut self, repo_path: String, forget_errors: bool) {
        *self.due_now.entry(repo_path).or_insert(false) |= forget_errors;
    }
}

impl Default for LinearAutoState {
    fn default() -> Self {
        Self {
            instance_id: uuid::Uuid::new_v4().to_string(),
            #[cfg(not(test))]
            claim_verify_delay: tempest_linear::DEFAULT_CLAIM_VERIFY_DELAY,
            #[cfg(test)]
            claim_verify_delay: Duration::ZERO,
            in_flight_repos: HashSet::new(),
            in_flight_slots: HashMap::new(),
            in_flight_cancel: HashMap::new(),
            in_flight_recovered_worktrees: HashMap::new(),
            in_process_claims: Arc::new(parking_lot::Mutex::new(HashSet::new())),
            last_poll: HashMap::new(),
            due_now: HashMap::new(),
            status: HashMap::new(),
            locally_claimed: Arc::new(parking_lot::Mutex::new(HashSet::new())),
            paused: PerTracker::default(),
            paused_flag: PerTracker::default(),
            teams: PerTracker::default(),
            teams_loading: PerTracker::default(),
            recovered_on_startup: HashSet::new(),
            has_pending_launches: HashSet::new(),
            listing_started: false,
            listed_started: None,
            unlisted: HashMap::new(),
            in_flight_claim_ids: Arc::new(parking_lot::Mutex::new(HashSet::new())),
            settling_claims: false,
            settled_claims: None,
            claim_release_errors: HashMap::new(),
            on_record: LaunchesOnRecord::default(),
            saving_auto_pickup: HashSet::new(),
            pending_auto_pickup_save: HashMap::new(),
        }
    }
}

/// What Settings shows while the global limit on active agents
/// keeps pickup from starting another agent.
fn agent_cap_wait_message(active: usize, cap: usize) -> String {
    format!(
        "Waiting for a free agent slot: {active} of {cap} allowed agents are active. Idle agents don't count; maxConcurrentAgents in config.json sets the limit."
    )
}

/// What the settings add to the prompts of tickets from one tracker.
#[derive(Clone, Debug, Default)]
struct PromptSettings {
    request_pr: bool,
    /// Instructions for every repository, and for this one.
    everywhere: Option<String>,
    here: Option<String>,
    /// What the repository is kept with here. On a host it is Git.
    vcs: Option<VcsType>,
}

impl PromptSettings {
    /// The prompt of the agent that starts in `worktree_path`.
    fn prompt(&self, issue: &IssueDetail, images: &SavedImages, worktree_path: &str) -> String {
        let prompt = auto_pickup_agent_prompt(
            issue,
            images,
            self.request_pr,
            self.everywhere.as_deref(),
            self.here.as_deref(),
        );
        match self.vcs {
            Some(vcs) if is_on_host(worktree_path) => prompt_on_host(vcs, prompt),
            _ => prompt,
        }
    }
}

/// Whether the agent of a launch has been started, and how that is told on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LaunchState {
    /// Not started, with no mark file (a local worktree, an older host record
    /// from before marks existed, or a launch not yet recorded).
    #[default]
    Unstarted,
    /// A host launch with a mark file in `linear-unstarted-launches/`:
    /// unstarted while the file is there, started once it is gone.
    Marked(uuid::Uuid),
    /// A host launch recorded as already started, without a mark file: only its
    /// worktree is left to list in `hosts.json`.
    Started,
}

impl LaunchState {
    fn mark(self) -> Option<uuid::Uuid> {
        match self {
            Self::Marked(mark) => Some(mark),
            Self::Unstarted | Self::Started => None,
        }
    }

    fn take_mark(&mut self) -> Option<uuid::Uuid> {
        let mark = self.mark()?;
        *self = Self::Unstarted;
        Some(mark)
    }
}

/// Durable record of a newly created ticket worktree whose agent has not yet
/// finished launching. Persisted to `linear-pending-launches.json` so a crash
/// or restart between `create_worktree_from_issue` and `control.launch` resumes
/// the agent instead of stranding a pickup slot. One on a host stays until the
/// worktree is listed in the saved `hosts.json` (`AppCore::keep_on_host`):
/// nothing else would tell a restarted Tempest of a new clone there.
#[derive(Clone, Debug)]
struct PendingLinearLaunch {
    tracker: IssueTracker,
    repo_id: String,
    repo_path: String,
    worktree_path: String,
    issue_label: String,
    issue_title: String,
    agent_kind: AgentKind,
    prompt: String,
    /// Whether the prepare script of its worktree on a host has yet to run to
    /// its end. The next run starts it again: cut off, it leaves the worktree
    /// half prepared, and nobody is there to finish it.
    unprepared: bool,
    /// What the user is to be told about it once the agent is started.
    prepare_warning: Option<String>,
    /// For a local Jujutsu worktree whose prepare script was deferred, the
    /// bookmark name to create at `@` once preparation finishes.
    jj_bookmark: Option<String>,
    /// How many of the ticket's comments `prompt` was made from.
    comments: usize,
    /// The ticket, while its images are not all saved in the worktree. `prompt`
    /// says so until they are, and the next run gets them again.
    images_of: Option<LinkedIssue>,
    /// What the user is to be told about them once the agent is started.
    images_warning: Option<String>,
    /// What tells the clone a worktree on a host was made in.
    made_from: MadeFrom,
    /// Whether the agent of a worktree on a host was started, and which mark
    /// file in `linear-unstarted-launches/` tracks it ([`mark_unstarted`]).
    /// After it is started, the worktree is only left to list.
    state: LaunchState,
    /// Whether the launch was written after tracker answers were cleaned of
    /// keys. Older launches without this flag may hold a key from an earlier
    /// sign-in that is no longer kept in the Keychain.
    answers_cleaned: bool,
    /// Unknown fields written by another version, preserved across rewrites.
    extra: BTreeMap<String, serde_json::Value>,
}

const PENDING_LAUNCH_KNOWN_FIELDS: &[&str] = &[
    "tracker",
    "repoId",
    "repoPath",
    "worktreePath",
    "issueLabel",
    "issueTitle",
    "agentKind",
    "prompt",
    "unprepared",
    "prepareWarning",
    "jjBookmark",
    "comments",
    "imagesOf",
    "imagesWarning",
    "hostRemote",
    "hostCommit",
    "hostNewClone",
    "unstarted",
    "started",
    "answersCleaned",
];

impl PendingLinearLaunch {
    fn to_json(&self) -> serde_json::Value {
        let mut value = serde_json::json!({
            "tracker": self.tracker,
            "repoId": self.repo_id,
            "repoPath": self.repo_path,
            "worktreePath": self.worktree_path,
            "issueLabel": self.issue_label,
            "issueTitle": self.issue_title,
            "agentKind": self.agent_kind,
            "prompt": self.prompt,
            "unprepared": self.unprepared,
            "prepareWarning": self.prepare_warning,
            "jjBookmark": self.jj_bookmark,
            "comments": self.comments,
            "imagesOf": self.images_of,
            "imagesWarning": self.images_warning,
            "hostRemote": self.made_from.remote,
            "hostCommit": self.made_from.commit,
            "hostNewClone": self.made_from.new_clone,
            "unstarted": self.state.mark().map(|mark| mark.to_string()),
            "started": self.state == LaunchState::Started,
            "answersCleaned": self.answers_cleaned,
        });
        if let Some(obj) = value.as_object_mut() {
            for (key, extra_value) in &self.extra {
                obj.entry(key.clone()).or_insert_with(|| extra_value.clone());
            }
        }
        value
    }

    fn from_json(v: &serde_json::Value) -> Option<Self> {
        let obj = v.as_object()?;
        let extra = obj
            .iter()
            .filter(|(k, _)| !PENDING_LAUNCH_KNOWN_FIELDS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        Some(Self {
            // Linear was the only one before this was recorded.
            tracker: match v.get("tracker") {
                Some(tracker) => serde_json::from_value(tracker.clone()).ok()?,
                None => IssueTracker::Linear,
            },
            repo_id: v["repoId"].as_str()?.to_owned(),
            repo_path: v["repoPath"].as_str()?.to_owned(),
            worktree_path: v["worktreePath"].as_str()?.to_owned(),
            issue_label: v["issueLabel"].as_str()?.to_owned(),
            issue_title: v["issueTitle"].as_str()?.to_owned(),
            agent_kind: serde_json::from_value(v["agentKind"].clone()).ok()?,
            prompt: v["prompt"].as_str()?.to_owned(),
            // Older versions did not say. What cannot be read is not taken for
            // prepared.
            unprepared: !matches!(v.get("unprepared"), None | Some(serde_json::Value::Bool(false))),
            prepare_warning: v["prepareWarning"].as_str().map(str::to_owned),
            jj_bookmark: v["jjBookmark"].as_str().map(str::to_owned),
            comments: v["comments"].as_u64().unwrap_or_default() as usize,
            images_of: serde_json::from_value(v["imagesOf"].clone()).unwrap_or_default(),
            images_warning: v["imagesWarning"].as_str().map(str::to_owned),
            made_from: MadeFrom {
                remote: v["hostRemote"].as_str().map(str::to_owned),
                commit: v["hostCommit"].as_str().map(str::to_owned),
                new_clone: v["hostNewClone"].as_str().map(str::to_owned),
            },
            state: match v["unstarted"].as_str().and_then(|mark| mark.parse().ok()) {
                Some(mark) => LaunchState::Marked(mark),
                None if v["started"] == true => LaunchState::Started,
                None => LaunchState::Unstarted,
            },
            answers_cleaned: matches!(v.get("answersCleaned"), Some(serde_json::Value::Bool(true))),
            extra,
        })
    }

    /// Its ticket's identifier without the tracker's key, for when the launch
    /// was saved before answers were cleaned. For a legacy record without
    /// `answersCleaned`, only a short alphabetic bare identifier (such as
    /// `TEM-9`, never an 8+ character alphanumeric team prefix that could be a
    /// key like `DEMO1234-7`) is shown, even after rotating keys or switching
    /// to Claude.
    fn shown_label(&self, trackers: &Providers) -> String {
        let client = trackers[self.tracker].client();
        if !self.answers_cleaned && !is_safe_legacy_identifier(&self.issue_label) {
            return "[REDACTED]".to_owned();
        }
        client.without_secret(&self.issue_label)
    }

    /// Its ticket's title without the tracker's key, for the same reason.
    fn shown_title(&self, trackers: &Providers) -> String {
        if !self.answers_cleaned {
            return "[REDACTED]".to_owned();
        }
        trackers[self.tracker].client().without_secret(&self.issue_title)
    }

    /// `text` with this launch's worktree path and folder name replaced by
    /// `[REDACTED]` when the launch is legacy or its folder name contains a
    /// piece of the tracker's key.
    fn hide_worktree_in(&self, trackers: &Providers, text: &str) -> String {
        let client = trackers[self.tracker].client();
        let folder = tempest_core::hosts::parse_host_path(&self.worktree_path)
            .map(|(_, folder)| folder)
            .unwrap_or(&self.worktree_path);
        let name = folder.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or(folder);
        if !self.answers_cleaned || client.is_secret_in_name(name) {
            let shown_path =
                tempest_core::host_worktrees::without_secrets_in_path(&self.worktree_path);
            let shown_folder = tempest_core::host_worktrees::without_secrets_in_path(folder);
            let mut needles = [
                self.worktree_path.clone(),
                one_line(&self.worktree_path),
                shown_path.clone(),
                one_line(&shown_path),
                folder.to_owned(),
                one_line(folder),
                shown_folder.clone(),
                one_line(&shown_folder),
                name.to_owned(),
                one_line(name),
            ];
            needles.sort_by_key(|needle| std::cmp::Reverse(needle.len()));
            let mut out = text.to_owned();
            for needle in needles {
                if !needle.is_empty() {
                    out = out.replace(&needle, "[REDACTED]");
                }
            }
            out
        } else {
            text.to_owned()
        }
    }

    /// `why` without the tracker's key, including where it appears in the
    /// launch's own worktree path or folder name.
    fn shown_error(&self, trackers: &Providers, why: &str) -> String {
        let out = self.hide_worktree_in(trackers, why);
        trackers[self.tracker].client().redact_kept_secret_folded(&out)
    }

    /// Its prompt without the tracker's key, for when the launch was saved
    /// before answers were cleaned or its worktree folder name contains a piece
    /// of the key.
    fn shown_prompt(&self, trackers: &Providers, rebuilt: bool) -> String {
        if self.answers_cleaned || rebuilt {
            let prompt = trackers[self.tracker].client().redact_kept_secret_prompt(&self.prompt);
            self.hide_worktree_in(trackers, &prompt)
        } else {
            "[REDACTED]".to_owned()
        }
    }

    /// Its prepare warning without the tracker's key, for when it was saved on
    /// disk or mentions a worktree folder named after the key.
    fn shown_prepare_warning(&self, trackers: &Providers, from_disk: bool) -> Option<String> {
        let warning = self.prepare_warning.as_deref()?;
        if from_disk && !self.answers_cleaned {
            return Some("[REDACTED]".to_owned());
        }
        let client = trackers[self.tracker].client();
        let cleaned = if from_disk {
            client.without_secret_folded(warning)
        } else {
            client.redact_kept_secret_folded(warning)
        };
        Some(self.shown_error(trackers, &cleaned))
    }

    /// Its ticket, as one whose pending launch could not be resumed and stays
    /// on record to be retried in every check.
    fn failed(&self, trackers: &Providers, why: String) -> FailedTicket {
        FailedTicket {
            id: self.issue_label.to_ascii_uppercase(),
            shown_id: self.shown_label(trackers).to_ascii_uppercase(),
            why: self.shown_error(trackers, &why),
            kept_branch: None,
            worktree: Some(self.worktree_path.clone()),
            available: false,
            retry_each_check: true,
        }
    }

    /// Its ticket, as one whose pending launch was given up and dropped.
    fn abandoned(&self, trackers: &Providers, why: String) -> FailedTicket {
        let mut ticket = self.failed(trackers, why);
        ticket.retry_each_check = false;
        ticket
    }

    /// Whether its agent was started, and its worktree is left to list. None
    /// when that cannot be told: it is neither started again nor forgotten.
    fn is_started(&self, paths: &Paths) -> Option<bool> {
        match self.state {
            LaunchState::Unstarted => Some(false),
            LaunchState::Started => Some(true),
            LaunchState::Marked(mark) => {
                unstarted_mark(paths, &mark).try_exists().ok().map(|there| !there)
            }
        }
    }

    /// Bring what is on record of it up to date. One that is not on record
    /// stays so: only [`Self::record_new`] sees to its mark.
    fn record(&self, paths: &Paths) -> io::Result<()> {
        update_pending_launches_if_changed(paths, |map| {
            let Some(on_record) = map.get_mut(&self.worktree_path) else {
                return false;
            };
            let preserved = self.extra.is_empty().then(|| std::mem::take(&mut on_record.extra));
            on_record.clone_from(self);
            if let Some(extra) = preserved {
                on_record.extra = extra;
            }
            true
        })
    }

    /// Make its prompt, for now one that says the ticket's images are missing.
    /// It is put on record like that before they are saved
    /// ([`Self::save_images`]): on a host that can take minutes, and an agent
    /// has to be started even if Tempest ends meanwhile.
    fn prompt_without_images(
        &mut self,
        issue: &IssueDetail,
        images: &DownloadedImages,
        settings: &PromptSettings,
    ) {
        let unsaved = images.unsaved("Tempest ended before it was saved");
        self.prompt = settings.prompt(issue, &unsaved, &self.worktree_path);
        self.comments = issue.comments.len();
        self.images_of = (!images.is_empty()).then(|| issue.to_linked());
        self.images_warning = None;
    }

    /// Put the launch in a worktree just made on record. One on a host needs
    /// its mark as well. After an error nothing is on record, and a Tempest
    /// that ended would leave the ticket without an agent.
    fn record_new(&mut self, paths: &Paths) -> io::Result<()> {
        if is_on_host(&self.worktree_path) {
            self.state = LaunchState::Marked(mark_unstarted(paths)?);
        }
        let recorded = update_pending_launches(paths, |map| {
            map.insert(self.worktree_path.clone(), self.clone());
        });
        if recorded.is_err()
            && let Some(mark) = self.state.take_mark()
        {
            let _ = std::fs::remove_file(unstarted_mark(paths, &mark));
        }
        recorded
    }

    /// Take note that the agent in this worktree was started. The record of one
    /// on a host stays until the worktree is listed, even if it had no mark or
    /// could not be put on record before the launch.
    fn note_started(&mut self, paths: &Paths) {
        if !is_on_host(&self.worktree_path) {
            drop_launch(paths, &self.worktree_path);
            return;
        }
        if let LaunchState::Marked(mark) = self.state {
            match std::fs::remove_file(unstarted_mark(paths, &mark)) {
                Ok(()) => return,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return,
                Err(_) => {}
            }
        }
        if self.state == LaunchState::Started {
            return;
        }
        // Without a removable mark (an older record, an unreachable mark
        // folder, or a launch that could not be recorded before starting),
        // record it as already started so a quit before `hosts.json` is saved
        // does not lose the worktree. If that cannot be written either, drop
        // any unstarted record so the agent is not started a second time.
        let mut started = self.clone();
        started.state = LaunchState::Started;
        started.unprepared = false;
        started.images_of = None;
        let recorded = update_pending_launches(paths, |map| {
            map.insert(started.worktree_path.clone(), started);
        });
        if recorded.is_ok() {
            self.state = LaunchState::Started;
        } else {
            drop_launch(paths, &self.worktree_path);
        }
    }

    /// Prepare its worktree on a host with `run`, and put on record what came of
    /// it. It has to be on record as `unprepared` by then: a script can take
    /// minutes, and an agent has to be started even if Tempest ends meanwhile.
    ///
    /// `run` gives an error when the script could not be run to its end. It
    /// stays on record as still to be run, and its agent is not to be started
    /// before it was.
    fn prepare(
        &mut self,
        paths: &Paths,
        trackers: &Providers,
        run: impl FnOnce() -> Result<Option<String>, String>,
    ) -> Result<(), String> {
        let clean = |warning: String| {
            let cleaned = trackers[self.tracker].client().redact_kept_secret_folded(&warning);
            self.shown_error(trackers, &cleaned)
        };
        let result = run()
            .map(|warning| warning.map(&clean))
            .map_err(|error| clean(format!("The prepare script could not be run: {error}")));
        self.unprepared = result.is_err();
        self.prepare_warning = result.clone().unwrap_or_else(Some);
        // If this fails, what is on record still has it as to be run.
        let _ = self.record(paths);
        result.map(drop)
    }

    /// Save the ticket's images with `save`, and put the prompt that has them
    /// on record.
    ///
    /// `save` gives an error when it could not try. The agent does without them
    /// if it is started now, but they stay on record as still to be got, for
    /// when it has to wait.
    fn save_images(
        &mut self,
        paths: &Paths,
        trackers: &Providers,
        issue: &IssueDetail,
        images: DownloadedImages,
        settings: &PromptSettings,
        save: impl FnOnce(DownloadedImages) -> Result<SavedImages, SavedImages>,
    ) {
        if self.images_of.is_none() {
            return;
        }
        let result = save(images);
        let (Ok(saved) | Err(saved)) = &result;
        self.prompt = settings.prompt(issue, saved, &self.worktree_path);
        self.prompt = self.shown_prompt(trackers, true);
        self.images_warning = saved
            .warning(self.tracker.name(), &issue.label())
            .map(|warning| self.shown_error(trackers, &warning));
        if result.is_ok() {
            self.images_of = None;
        }
        // If this fails, what is on record still has them as to be got.
        let _ = self.record(paths);
    }

    /// Get the images that the run which made the worktree did not get to
    /// saving. If the ticket cannot be read again its agent does without: the
    /// prompt says how else to see them. Returns whether `self.prompt` was
    /// rebuilt from a newly fetched issue.
    fn get_images_again(
        &mut self,
        paths: &Paths,
        trackers: &Providers,
        settings: &PerTracker<PromptSettings>,
        save: impl FnOnce(DownloadedImages) -> Result<SavedImages, SavedImages>,
    ) -> bool {
        let Some(reference) = self.images_of.as_ref().map(LinkedIssue::reference) else {
            if let Some(warning) = self.images_warning.take() {
                self.images_warning = Some(if !self.answers_cleaned {
                    "[REDACTED]".to_owned()
                } else {
                    let cleaned = trackers[self.tracker].client().without_secret_folded(&warning);
                    self.shown_error(trackers, &cleaned)
                });
            }
            return false;
        };
        let tracker = self.tracker;
        if !self.answers_cleaned
            && reference.identifier.as_deref().is_none_or(|id| !is_safe_legacy_identifier(id))
        {
            self.images_warning = Some(format!(
                "The agent did not get the images of {tracker} issue {}.",
                one_line(&self.shown_label(trackers))
            ));
            return false;
        }
        let read = trackers[tracker].fetch_with_warning(&reference);
        // The prompt on record has the comments there were. One without them
        // would be worse than one without images.
        let read = read.and_then(|(issue, warning)| {
            let incomplete = warning.is_some() || issue.comments_truncated;
            if incomplete && issue.comments.len() < self.comments {
                let why = || "not all of its comments could be read".to_owned();
                return Err(warning.unwrap_or_else(why));
            }
            Ok(issue)
        });
        match read {
            Ok(issue) => {
                let images = trackers[tracker].client().download_images(&issue);
                let settings = &settings[tracker];
                self.prompt_without_images(&issue, &images, settings);
                // If this fails, the launch is still on record as it was read.
                let _ = self.record(paths);
                self.save_images(paths, trackers, &issue, images, settings, save);
                true
            }
            Err(mut error) => {
                if !self.answers_cleaned
                    && let Some(wanted) = &reference.workspace
                    && !wanted.is_empty()
                {
                    error = error.replace(wanted, "[REDACTED]");
                }
                let error = self.shown_error(trackers, &error);
                self.images_warning = Some(format!(
                    "The agent did not get the images of {tracker} issue {}: {error}",
                    one_line(&self.shown_label(trackers))
                ));
                false
            }
        }
    }
}

static PENDING_LAUNCH_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Whether `text` is a bare ticket identifier whose team prefix is short and
/// alphabetic (such as `TEM-9`), so a legacy record cannot smuggle an 8+
/// character alphanumeric key in the team prefix (such as `DEMO1234-7`).
fn is_safe_legacy_identifier(text: &str) -> bool {
    parse_identifier(text).is_some()
        && text.trim().split_once('-').is_some_and(|(team, _)| {
            team.len() < 8 && team.bytes().all(|b| b.is_ascii_alphabetic())
        })
}

const PENDING_LAUNCHES_FILE: &str = "linear-pending-launches.json";
const UNSTARTED_DIR: &str = "linear-unstarted-launches";

fn unstarted_mark(paths: &Paths, mark: &uuid::Uuid) -> PathBuf {
    paths.root().join(UNSTARTED_DIR).join(mark.to_string())
}

/// Make the file that says an agent has yet to be started. It is taken away
/// once it was, which works on a full disk. A record that could not be written
/// again would have the agent started a second time.
fn mark_unstarted(paths: &Paths) -> io::Result<uuid::Uuid> {
    let mark = uuid::Uuid::new_v4();
    write_atomic_private_under(paths.root(), &[UNSTARTED_DIR], &mark.to_string(), b"")?;
    Ok(mark)
}

fn pending_launches_path(paths: &Paths) -> PathBuf {
    paths.root().join(PENDING_LAUNCHES_FILE)
}

enum TopLevelPendingLaunches {
    Object(Vec<(String, serde_json::Value)>),
    Duplicate,
    NotObject,
}

impl<'de> serde::Deserialize<'de> for TopLevelPendingLaunches {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = TopLevelPendingLaunches;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(TopLevelPendingLaunches::NotObject)
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(TopLevelPendingLaunches::NotObject)
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(TopLevelPendingLaunches::NotObject)
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(TopLevelPendingLaunches::NotObject)
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(TopLevelPendingLaunches::NotObject)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(TopLevelPendingLaunches::NotObject)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(TopLevelPendingLaunches::NotObject)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut seen = HashSet::new();
                let mut entries = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, serde_json::Value>()? {
                    if !seen.insert(key.clone()) {
                        while map
                            .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                            .is_some()
                        {}
                        return Ok(TopLevelPendingLaunches::Duplicate);
                    }
                    entries.push((key, value));
                }
                Ok(TopLevelPendingLaunches::Object(entries))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Default)]
struct PendingLaunchesFile {
    launches: BTreeMap<String, PendingLinearLaunch>,
    /// Entries this version does not understand (or whose outer key does not
    /// match `worktreePath`), kept verbatim so writes never drop or overwrite
    /// them while readable launches can still be added, updated and removed
    /// normally.
    unreadable: BTreeMap<String, serde_json::Value>,
}

/// Read the waiting launches on disk. Only a missing file counts as empty;
/// any read error, invalid JSON, non-object root or duplicate entry key is an
/// error so a write never replaces what it could not read. Individual entries
/// this version does not understand or whose key does not match `worktreePath`
/// are kept verbatim in `unreadable`.
fn read_pending_launches_unlocked(paths: &Paths) -> io::Result<PendingLaunchesFile> {
    let path = pending_launches_path(paths);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(PendingLaunchesFile::default());
        }
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("could not read {PENDING_LAUNCHES_FILE}: {error}"),
            ));
        }
    };
    let entries = match serde_json::from_slice(&bytes) {
        Ok(TopLevelPendingLaunches::Object(entries)) => entries,
        Ok(TopLevelPendingLaunches::Duplicate) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{PENDING_LAUNCHES_FILE} has duplicate entries"),
            ));
        }
        Ok(TopLevelPendingLaunches::NotObject) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{PENDING_LAUNCHES_FILE} is not a JSON object"),
            ));
        }
        Err(error) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{PENDING_LAUNCHES_FILE} is not valid JSON: {error}"),
            ));
        }
    };
    let mut file = PendingLaunchesFile::default();
    for (key, value) in entries {
        match PendingLinearLaunch::from_json(&value) {
            Some(launch) if launch.worktree_path == key => {
                file.launches.insert(key, launch);
            }
            _ => {
                file.unreadable.insert(key, value);
            }
        }
    }
    Ok(file)
}

fn read_pending_launches(paths: &Paths) -> io::Result<PendingLaunchesFile> {
    let _guard = PENDING_LAUNCH_LOCK.lock();
    read_pending_launches_unlocked(paths)
}

fn load_pending_launches(paths: &Paths) -> BTreeMap<String, PendingLinearLaunch> {
    read_pending_launches(paths).map(|file| file.launches).unwrap_or_default()
}

/// A worktree that a launch is on record for.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LaunchOnRecord {
    worktree_path: String,
    repo_path: String,
    /// As [`PendingLinearLaunch::is_started`] has it.
    started: Option<bool>,
}

/// The launches on record, as they were at one time.
/// What is drawn goes by this: the records themselves are on disk.
#[derive(Clone, Debug, Default)]
pub(super) struct LaunchesOnRecord {
    /// When they were read; none before the first time.
    as_of: Option<Instant>,
    /// True when the file existed but could not be read or parsed, so a newer
    /// failed read does not erase what was already known.
    unreadable: bool,
    launches: Vec<LaunchOnRecord>,
}

impl LaunchesOnRecord {
    /// Read them from disk.
    pub fn read(paths: &Paths) -> Self {
        // Held throughout, so that of two readings the later has what is newer.
        let _guard = PENDING_LAUNCH_LOCK.lock();
        let (unreadable, launches) = match read_pending_launches_unlocked(paths) {
            Ok(file) => {
                let launches = file
                    .launches
                    .into_values()
                    .map(|launch| LaunchOnRecord {
                        started: launch.is_started(paths),
                        worktree_path: launch.worktree_path,
                        repo_path: launch.repo_path,
                    })
                    .collect();
                (false, launches)
            }
            Err(_) => (true, Vec::new()),
        };
        Self { as_of: Some(Instant::now()), unreadable, launches }
    }

    /// The worktrees on hosts they are for, of whichever repository.
    pub fn worktrees(&self) -> Vec<String> {
        self.launches
            .iter()
            .filter(|launch| is_on_host(&launch.worktree_path))
            .map(|launch| launch.worktree_path.clone())
            .collect()
    }

    /// Whether `worktree_path` has a launch on record whose agent is not known
    /// to have started yet.
    pub fn has_unstarted(&self, worktree_path: &str) -> bool {
        self.launches
            .iter()
            .any(|launch| launch.started != Some(true) && launch.worktree_path == worktree_path)
    }
}

/// Change which launches are on record, writing only when `f` returns `true`.
/// Refuses to write if the existing file cannot be read or is not a JSON
/// object, preserves any entries this version does not understand, and leaves
/// the file as it was after an error.
fn update_pending_launches_if_changed(
    paths: &Paths,
    f: impl FnOnce(&mut BTreeMap<String, PendingLinearLaunch>) -> bool,
) -> io::Result<()> {
    let _guard = PENDING_LAUNCH_LOCK.lock();
    let mut file = read_pending_launches_unlocked(paths)?;
    let marks = |map: &BTreeMap<String, PendingLinearLaunch>| -> HashSet<uuid::Uuid> {
        map.values().filter_map(|launch| launch.state.mark()).collect()
    };
    let before = marks(&file.launches);
    if !f(&mut file.launches) {
        return Ok(());
    }
    if file.launches.keys().any(|key| file.unreadable.contains_key(key)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{PENDING_LAUNCHES_FILE} has an entry that cannot be read"),
        ));
    }
    let after = marks(&file.launches);
    if file.launches.is_empty() && file.unreadable.is_empty() {
        match std::fs::remove_file(pending_launches_path(paths)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    } else {
        let mut obj = serde_json::Map::new();
        for (k, v) in file.unreadable {
            obj.insert(k, v);
        }
        for (k, v) in file.launches {
            obj.insert(k, v.to_json());
        }
        let bytes = serde_json::to_vec_pretty(&serde_json::Value::Object(obj))?;
        write_atomic_private_under(paths.root(), &[], PENDING_LAUNCHES_FILE, &bytes)?;
    }
    for mark in before.difference(&after) {
        let _ = std::fs::remove_file(unstarted_mark(paths, mark));
    }
    Ok(())
}

/// Change which launches are on record. After an error it is as it was.
fn update_pending_launches(
    paths: &Paths,
    f: impl FnOnce(&mut BTreeMap<String, PendingLinearLaunch>),
) -> io::Result<()> {
    update_pending_launches_if_changed(paths, |map| {
        f(map);
        true
    })
}

/// Take a launch off the record. If that cannot be written, a later run looks
/// at its worktree again.
fn drop_launch(paths: &Paths, worktree_path: &str) {
    let _ = update_pending_launches_if_changed(paths, |map| map.remove(worktree_path).is_some());
}

/// Drop the record of a launch, unless its agent has yet to be started.
pub(super) fn forget_started_launch(paths: &Paths, worktree_path: &str) {
    let _ = update_pending_launches_if_changed(paths, |map| {
        let before = map.len();
        map.retain(|path, launch| path != worktree_path || launch.is_started(paths) != Some(true));
        map.len() != before
    });
}

/// Durable record of a ticket claim while its worktree is still being set up
/// (cloning on an SSH host, fetching, or running `git worktree add`), before
/// [`PendingLinearLaunch::record_new`] takes over. Persisted to
/// `linear-pending-claims.json` so quitting before there is a recorded launch
/// adopts any finished clone, removes any unrecorded worktree, and returns the
/// ticket to the tracker instead of stranding it In Progress without an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingLinearClaim {
    claim_id: String,
    tracker: IssueTracker,
    repo_id: String,
    repo_path: String,
    issue_id: String,
    issue_label: String,
    issue_url: String,
    /// True once `claim_issue_for_worktree_unless` returned `Claimed`.
    confirmed: bool,
    /// Whether claiming moved the issue's workflow state.
    moved: bool,
    available_status: String,
    in_progress_status: String,
    previous_state_id: Option<String>,
    claim_attachment_id: Option<String>,
    /// True once the tracker side needs no further rollback (either returned,
    /// already settled, or `move_to_in_progress` was off), leaving only host
    /// cleanup/adoption if a host was unreachable.
    ticket_settled: bool,
    clones: Vec<PendingHostClone>,
    worktree: Option<PendingWorktree>,
}

impl PendingLinearClaim {
    fn is_done(&self) -> bool {
        self.ticket_settled && self.clones.is_empty() && self.worktree.is_none()
    }

    fn to_json(&self) -> serde_json::Value {
        let clones: Vec<serde_json::Value> = self
            .clones
            .iter()
            .map(|clone| {
                serde_json::json!({
                    "machine": clone.machine,
                    "machineTarget": clone.machine_target,
                    "machineId": clone.machine_id,
                    "path": clone.path,
                    "remoteFingerprint": clone.remote_fingerprint,
                    "origin": clone.origin,
                    "managed": clone.managed,
                })
            })
            .collect();
        let worktree = self.worktree.as_ref().map(|wt| {
            serde_json::json!({
                "path": wt.path,
                "branch": wt.branch,
                "branchAt": wt.branch_at,
                "hostRepo": wt.host_repo,
                "machineTarget": wt.machine_target,
                "machineId": wt.machine_id,
                "hostRemote": wt.made_from.remote,
                "hostCommit": wt.made_from.commit,
                "hostNewClone": wt.made_from.new_clone,
            })
        });
        serde_json::json!({
            "claimId": self.claim_id,
            "tracker": self.tracker,
            "repoId": self.repo_id,
            "repoPath": self.repo_path,
            "issueId": self.issue_id,
            "issueLabel": self.issue_label,
            "issueUrl": self.issue_url,
            "confirmed": self.confirmed,
            "moved": self.moved,
            "availableStatus": self.available_status,
            "inProgressStatus": self.in_progress_status,
            "previousStateId": self.previous_state_id,
            "claimAttachmentId": self.claim_attachment_id,
            "ticketSettled": self.ticket_settled,
            "clones": clones,
            "worktree": worktree,
        })
    }

    fn from_json(v: &serde_json::Value) -> Option<Self> {
        let clones = match v.get("clones") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .map(|item| {
                    Some(PendingHostClone {
                        machine: item["machine"].as_str()?.to_owned(),
                        machine_target: item["machineTarget"].as_str()?.to_owned(),
                        machine_id: item["machineId"].as_str()?.to_owned(),
                        path: item["path"].as_str()?.to_owned(),
                        remote_fingerprint: item["remoteFingerprint"].as_str()?.to_owned(),
                        origin: serde_json::from_value::<RemoteId>(item["origin"].clone()).ok()?,
                        managed: item["managed"].as_bool().unwrap_or(false),
                    })
                })
                .collect::<Option<Vec<_>>>()?,
            Some(_) => return None,
        };
        let worktree = match v.get("worktree") {
            None | Some(serde_json::Value::Null) => None,
            Some(wt) => Some(PendingWorktree {
                path: wt["path"].as_str()?.to_owned(),
                branch: wt["branch"].as_str()?.to_owned(),
                branch_at: wt["branchAt"].as_str().map(str::to_owned),
                host_repo: wt["hostRepo"].as_str().map(str::to_owned),
                machine_target: wt["machineTarget"].as_str().map(str::to_owned),
                machine_id: wt["machineId"].as_str().map(str::to_owned),
                made_from: MadeFrom {
                    remote: wt["hostRemote"].as_str().map(str::to_owned),
                    commit: wt["hostCommit"].as_str().map(str::to_owned),
                    new_clone: wt["hostNewClone"].as_str().map(str::to_owned),
                },
            }),
        };
        Some(Self {
            claim_id: v["claimId"].as_str()?.to_owned(),
            tracker: serde_json::from_value(v["tracker"].clone()).ok()?,
            repo_id: v["repoId"].as_str()?.to_owned(),
            repo_path: v["repoPath"].as_str()?.to_owned(),
            issue_id: v["issueId"].as_str()?.to_owned(),
            issue_label: v["issueLabel"].as_str()?.to_owned(),
            issue_url: v["issueUrl"].as_str()?.to_owned(),
            confirmed: v["confirmed"].as_bool().unwrap_or(false),
            moved: v["moved"].as_bool().unwrap_or(false),
            available_status: v["availableStatus"].as_str().unwrap_or("Todo").to_owned(),
            in_progress_status: v["inProgressStatus"].as_str().unwrap_or("In Progress").to_owned(),
            previous_state_id: v["previousStateId"].as_str().map(str::to_owned),
            claim_attachment_id: v["claimAttachmentId"].as_str().map(str::to_owned),
            ticket_settled: v["ticketSettled"].as_bool().unwrap_or(false),
            clones,
            worktree,
        })
    }
}

static PENDING_CLAIM_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
const PENDING_CLAIMS_FILE: &str = "linear-pending-claims.json";

fn pending_claims_path(paths: &Paths) -> PathBuf {
    paths.root().join(PENDING_CLAIMS_FILE)
}

fn load_pending_claims_strict_unlocked(
    paths: &Paths,
) -> io::Result<BTreeMap<String, PendingLinearClaim>> {
    let path = pending_claims_path(paths);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(err),
    };
    let serde_json::Value::Object(entries) = serde_json::from_slice(&bytes)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pending claims file is not a JSON object",
        ));
    };
    let mut map = BTreeMap::new();
    for (k, v) in entries {
        let claim = PendingLinearClaim::from_json(&v).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "malformed pending claim entry")
        })?;
        map.insert(k, claim);
    }
    Ok(map)
}

fn load_pending_claims(paths: &Paths) -> BTreeMap<String, PendingLinearClaim> {
    let _guard = PENDING_CLAIM_LOCK.lock();
    let path = pending_claims_path(paths);
    let Ok(bytes) = std::fs::read(&path) else {
        return BTreeMap::new();
    };
    let Ok(serde_json::Value::Object(entries)) = serde_json::from_slice(&bytes) else {
        return BTreeMap::new();
    };
    entries.into_iter().filter_map(|(k, v)| Some((k, PendingLinearClaim::from_json(&v)?))).collect()
}

fn update_pending_claims(
    paths: &Paths,
    f: impl FnOnce(&mut BTreeMap<String, PendingLinearClaim>),
) -> io::Result<()> {
    let _guard = PENDING_CLAIM_LOCK.lock();
    let mut map = load_pending_claims_strict_unlocked(paths)?;
    f(&mut map);
    if map.is_empty() {
        match std::fs::remove_file(pending_claims_path(paths)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    } else {
        let obj: serde_json::Map<String, serde_json::Value> =
            map.into_iter().map(|(k, v)| (k, v.to_json())).collect();
        let bytes = serde_json::to_vec_pretty(&serde_json::Value::Object(obj))?;
        write_atomic_private_under(paths.root(), &[], PENDING_CLAIMS_FILE, &bytes)?;
    }
    Ok(())
}

fn record_pending_claim(paths: &Paths, claim: &PendingLinearClaim) -> io::Result<()> {
    update_pending_claims(paths, |map| {
        map.insert(claim.claim_id.clone(), claim.clone());
    })
}

fn drop_pending_claim(paths: &Paths, claim_id: &str) {
    let _ = update_pending_claims(paths, |map| {
        map.remove(claim_id);
    });
}

/// Drop an adopted clone from a pending claim record once `hosts.json` has
/// saved it; removes the entire claim entry if nothing else remains.
pub(super) fn forget_pending_claim_clone(
    paths: &Paths,
    claim_id: &str,
    machine: &str,
    clone_path: &str,
) {
    let _ = update_pending_claims(paths, |map| {
        let Some(claim) = map.get_mut(claim_id) else {
            return;
        };
        claim.clones.retain(|clone| !(clone.machine == machine && clone.path == clone_path));
        if claim.is_done() {
            map.remove(claim_id);
        }
    });
}

/// RAII guard that releases a claim ID from `in_flight_claim_ids` when dropped.
struct InFlightClaimIdGuard {
    ids: Arc<parking_lot::Mutex<HashSet<String>>>,
    claim_id: String,
}

impl InFlightClaimIdGuard {
    fn acquire(ids: &Arc<parking_lot::Mutex<HashSet<String>>>, claim_id: String) -> Option<Self> {
        let mut locked = ids.lock();
        if !locked.insert(claim_id.clone()) {
            return None;
        }
        Some(Self { ids: ids.clone(), claim_id })
    }
}

impl Drop for InFlightClaimIdGuard {
    fn drop(&mut self) {
        self.ids.lock().remove(&self.claim_id);
    }
}

/// Persists host clone/worktree progress into `linear-pending-claims.json`
/// before long remote operations run.
struct ClaimRecorder<'a> {
    paths: &'a Paths,
    claim: &'a mut PendingLinearClaim,
}

impl MakeProgress for ClaimRecorder<'_> {
    fn before_clone(&mut self, clone: PendingHostClone) -> Result<(), String> {
        self.claim.clones.push(clone);
        if let Err(error) = record_pending_claim(self.paths, self.claim) {
            self.claim.clones.pop();
            let folder = self.paths.root().display();
            return Err(format!("Tempest could not save the claim in {folder}: {error}"));
        }
        Ok(())
    }

    fn clone_not_made(&mut self, machine: &str, path: &str) {
        let before = self.claim.clones.len();
        self.claim.clones.retain(|clone| !(clone.machine == machine && clone.path == path));
        if self.claim.clones.len() != before {
            let _ = record_pending_claim(self.paths, self.claim);
        }
    }

    fn clone_made(&mut self, machine: &str, planned: &str, actual: &str) {
        if planned == actual {
            return;
        }
        let mut changed = false;
        for clone in &mut self.claim.clones {
            if clone.machine == machine && clone.path == planned {
                clone.path = actual.to_owned();
                changed = true;
            }
        }
        if changed {
            let _ = record_pending_claim(self.paths, self.claim);
        }
    }

    fn before_worktree(&mut self, worktree: PendingWorktree) -> Result<(), String> {
        self.claim.worktree = Some(worktree);
        if let Err(error) = record_pending_claim(self.paths, self.claim) {
            self.claim.worktree = None;
            let folder = self.paths.root().display();
            return Err(format!("Tempest could not save the claim in {folder}: {error}"));
        }
        Ok(())
    }
}

/// Run the repository's prepare script on this Mac, off the `WorktreeManager`
/// lock, under an exclusive per-worktree lock so a cut-off script from an
/// earlier run is stopped before starting it again. For a local Jujutsu
/// workspace with a deferred bookmark, creates the bookmark at `@` afterwards
/// so a script that runs `jj new` receives the bookmark on the new `@`.
fn prepare_here(
    paths: &Paths,
    manager: &parking_lot::Mutex<WorktreeManager>,
    repo_path: &str,
    path: &str,
    jj_bookmark: Option<&str>,
    left: bool,
) -> Result<Option<String>, String> {
    let (script, jj_tool) = {
        let mgr = manager.lock();
        let script = mgr.repo_settings(repo_path).prepare_script;
        let jj_tool = jj_bookmark.map(|_| (mgr.config().jj_path.clone(), mgr.resolver().clone()));
        (script, jj_tool)
    };
    let mut told = Vec::new();
    if !script.trim().is_empty() {
        let failed =
            tempest_core::worktree::prepare_worktree_exclusive(paths, &script, Path::new(path))?;
        if left {
            told.push(
                "Tempest had not seen the prepare script finish, so it ran it before starting the agent."
                    .to_owned(),
            );
        }
        told.extend(failed);
    }
    if let (Some(branch), Some((jj_path, resolver))) = (jj_bookmark, jj_tool) {
        told.extend(tempest_core::worktree::create_jj_bookmark(
            jj_path,
            resolver,
            Path::new(path),
            branch,
        ));
    }
    Ok((!told.is_empty()).then(|| told.join(" ")))
}

fn forget_claim_link(paths: &Paths, worktree_path: &str, claim: &PendingLinearClaim) {
    let expected = Ticket::new(claim.tracker, &claim.issue_label, &claim.issue_url);
    let _ = IssueLinkStore::update_if_changed(paths, |links| {
        links.get(worktree_path).and_then(Ticket::linked) == Some(expected.clone())
            && links.remove(worktree_path)
    });
}

/// Redact a stored claim's issue identifier against both the tracker's saved
/// key (matching [`PendingLinearLaunch::shown_label`]) and general/non-tracker
/// credentials (such as GitHub tokens, URL sign-ins, or `KEY=VALUE` pairs).
fn shown_claim_label(trackers: &Providers, tracker: IssueTracker, issue_label: &str) -> String {
    let client = trackers[tracker].client();
    if !is_safe_legacy_identifier(issue_label) && client.is_secret_in_name(issue_label) {
        return "[REDACTED]".to_owned();
    }
    let redacted = client.redact_kept_secret_folded(issue_label);
    let redacted = tempest_core::host_worktrees::without_secrets_in_output(&redacted);
    tempest_core::host_worktrees::shown_host_path(&redacted)
}

/// Redact the tracker key (including slugged pieces in the branch or worktree
/// name and keys split across diagnostic lines) from a kept-branch notice, then
/// flatten onto one line.
fn redact_kept_branch_notice(
    trackers: &Providers,
    tracker: IssueTracker,
    worktree_path: &str,
    branch_name: Option<&str>,
    message: &str,
) -> String {
    let client = trackers[tracker].client();
    // Redact the full tracker key (including folded across lines) FIRST so
    // replacing a shorter branch/folder needle cannot break a full key in a
    // diagnostic into an unredacted remainder.
    let mut out = client.redact_kept_secret_folded(message);
    let mut needles = Vec::new();
    if let Some(branch) = branch_name
        && client.is_secret_in_name(branch)
    {
        let shown = tempest_core::host_worktrees::shown_host_path(branch);
        needles.extend([branch.to_owned(), one_line(branch), shown]);
    }
    let folder = tempest_core::hosts::parse_host_path(worktree_path)
        .map(|(_, folder)| folder)
        .unwrap_or(worktree_path);
    let folder_name = folder.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or(folder);
    if client.is_secret_in_name(folder_name) {
        let shown_path = tempest_core::host_worktrees::shown_host_path(worktree_path);
        let shown_folder = tempest_core::host_worktrees::shown_host_path(folder);
        needles.extend([
            worktree_path.to_owned(),
            one_line(worktree_path),
            shown_path,
            folder.to_owned(),
            one_line(folder),
            shown_folder,
            folder_name.to_owned(),
            one_line(folder_name),
        ]);
    }
    needles.sort_by_key(|needle| std::cmp::Reverse(needle.len()));
    needles.dedup();
    for needle in needles {
        if !needle.is_empty() {
            out = out.replace(&needle, "[REDACTED]");
        }
    }
    one_line_error(&out)
}

#[derive(Default)]
struct SettledClaimResult {
    adopted_clones: Vec<AdoptedClone>,
    notices: Vec<String>,
    error: Option<String>,
    released_ticket: bool,
    worktrees_changed: bool,
    still_pending: bool,
}

enum ClaimHostAccess<'a> {
    TicketHosts(&'a TicketHosts),
    Direct {
        core: Option<(tempest_hc::HcClient, super::ticket_hosts::RunnerOn)>,
        folders: &'a tempest_core::hosts::HostFolders,
        local_origin: Option<String>,
        local_repo: Option<String>,
    },
}

impl ClaimHostAccess<'_> {
    fn keeps(&self, path: &str) -> bool {
        match self {
            Self::TicketHosts(hosts) => hosts.keeps(path),
            Self::Direct { folders, .. } => folders.find(path).is_some(),
        }
    }

    fn adopt_clone(
        &self,
        clone: &PendingHostClone,
    ) -> Result<
        Option<(super::ticket_hosts::MadeClone, Option<tempest_core::hosts::HostListing>)>,
        String,
    > {
        match self {
            Self::TicketHosts(hosts) => hosts.adopt_pending_clone(clone),
            Self::Direct { core: Some((client, runner_on)), folders, local_repo, .. } => {
                adopt_pending_clone_with(client, runner_on, folders, clone, local_repo.as_deref())
            }
            Self::Direct { core: None, .. } => Err("herdr-core is not running".to_owned()),
        }
    }

    fn discard_worktree(
        &self,
        paths: &Paths,
        wt: &PendingWorktree,
        control: Option<&Control>,
    ) -> Result<PendingWorktreeOutcome, String> {
        match self {
            Self::TicketHosts(hosts) => hosts.discard_pending_worktree(wt, control),
            Self::Direct { core: Some((client, runner_on)), local_origin, .. } => {
                discard_pending_worktree_with(
                    client,
                    runner_on,
                    paths,
                    wt,
                    local_origin.as_deref(),
                    control,
                )
            }
            Self::Direct { core: None, .. } => Err("herdr-core is not running".to_owned()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn settle_one_interrupted_claim(
    mut claim: PendingLinearClaim,
    paths: &Paths,
    trackers: &Providers,
    manager: Option<&Arc<parking_lot::Mutex<WorktreeManager>>>,
    hc_client: Option<&tempest_hc::HcClient>,
    hosts: &ClaimHostAccess<'_>,
    hook_binary: Option<&PathBuf>,
    mcp_binary: Option<&PathBuf>,
) -> SettledClaimResult {
    let mut out = SettledClaimResult::default();
    let shown_label = shown_claim_label(trackers, claim.tracker, &claim.issue_label);
    if let Some(wt) = &claim.worktree {
        match read_pending_launches(paths) {
            Ok(file) if file.launches.contains_key(&wt.path) => {
                drop_pending_claim(paths, &claim.claim_id);
                return out;
            }
            Ok(file) if file.unreadable.contains_key(&wt.path) => {
                out.still_pending = true;
                out.error = Some(format!(
                    "Could not read pending launch entry for {} issue {shown_label}",
                    claim.tracker,
                ));
                return out;
            }
            Ok(_) => {}
            Err(err) => {
                out.still_pending = true;
                out.error = Some(format!(
                    "Could not check pending launches for {} issue {shown_label}: {err}",
                    claim.tracker,
                ));
                return out;
            }
        }
    }

    // 1. Clean up any unrecorded worktree first (before listing adopted clones
    //    so a deleted worktree is not listed in the sidebar).
    let mut agent_running = false;
    let mut local_agent_check_failed = false;
    if let Some(wt) = claim.worktree.clone() {
        let control = hc_client.map(|client| {
            let caller = Caller {
                agent_id: None,
                worktree_path: Some(wt.path.clone()),
                cwd: wt.path.clone(),
                hc_terminal: None,
                host: None,
            };
            let mut control = Control::new(client.clone(), paths.clone(), caller);
            control.hook_binary = hook_binary.cloned();
            control.mcp_binary = mcp_binary.cloned();
            control.mcp_hint = mcp_binary.is_some();
            control.host_env = host_env(&wt.path);
            control
        });
        if is_on_host(&wt.path) {
            match hosts.discard_worktree(paths, &wt, control.as_ref()) {
                Ok(PendingWorktreeOutcome::AgentRunning) => {
                    agent_running = true;
                    claim.worktree = None;
                    claim.ticket_settled = true;
                }
                Ok(PendingWorktreeOutcome::Cleared { kept_branch }) => {
                    if let Some(warning) = kept_branch {
                        let warning = redact_kept_branch_notice(
                            trackers,
                            claim.tracker,
                            &wt.path,
                            Some(&wt.branch),
                            &warning,
                        );
                        out.notices
                            .push(format!("{} issue {shown_label}: {warning}", claim.tracker));
                    }
                    forget_claim_link(paths, &wt.path, &claim);
                    claim.worktree = None;
                }
                Err(_) => {
                    // Host unreachable or temporary error: keep worktree
                    // cleanup pending until the host is back, while still
                    // returning the ticket below.
                }
            }
        } else {
            let local_running =
                control.as_ref().map(|control| control.has_live_local_agent_in_worktree(&wt.path));
            match local_running {
                Some(Ok(true)) => {
                    agent_running = true;
                    claim.worktree = None;
                    claim.ticket_settled = true;
                }
                Some(Err(_)) => {
                    local_agent_check_failed = true;
                }
                Some(Ok(false)) | None => {
                    let removed = match manager {
                        Some(mgr) => mgr.lock().discard_unprepared_worktree(
                            &claim.repo_id,
                            &wt.path,
                            &wt.branch,
                        ),
                        None => Ok(false),
                    };
                    match removed {
                        Ok(did_remove) => {
                            out.worktrees_changed |= did_remove;
                            tempest_core::placement::release_worktree(paths, &wt.path);
                            forget_claim_link(paths, &wt.path, &claim);
                            claim.worktree = None;
                        }
                        Err(_) => {
                            // Keep pending to retry later.
                        }
                    }
                }
            }
        }
    }

    // 2. Adopt any newly finished host clones into `hosts.json`.
    let mut remaining_clones = Vec::new();
    for clone in std::mem::take(&mut claim.clones) {
        match hosts.adopt_clone(&clone) {
            Ok(Some((made, listed))) => {
                out.adopted_clones.push(AdoptedClone {
                    made,
                    listed,
                    claim_id: claim.claim_id.clone(),
                    clone_path: clone.path.clone(),
                });
                // Kept until `keep_adopted_clone`'s `save_host_folders_then`
                // confirms `hosts.json` is durably saved.
                remaining_clones.push(clone);
            }
            Ok(None) => {}
            Err(_) => {
                remaining_clones.push(clone);
            }
        }
    }
    claim.clones = remaining_clones;

    // 3. Release the ticket in the tracker unless already settled, an agent is
    //    already running there, or another live worktree is working on it.
    if !claim.ticket_settled && !agent_running && !local_agent_check_failed {
        let claim_ticket = Ticket::new(claim.tracker, &claim.issue_label, &claim.issue_url);
        let claimed_path = claim.worktree.as_ref().map(|w| w.path.as_str());
        let another_live = IssueLinkStore::load(paths).all().iter().any(|(wt_path, link)| {
            claimed_path != Some(wt_path.as_str())
                && Ticket::linked(link) == Some(claim_ticket.clone())
                && if is_on_host(wt_path) {
                    hosts.keeps(wt_path)
                } else {
                    Path::new(wt_path).exists()
                }
        });
        if another_live {
            claim.ticket_settled = true;
        } else {
            let client = trackers[claim.tracker].client();
            let id_or_label =
                if claim.issue_id.is_empty() { &claim.issue_label } else { &claim.issue_id };
            match client.release_interrupted_claim(
                id_or_label,
                &claim.issue_url,
                &claim.claim_id,
                claim.confirmed,
                claim.moved,
                &claim.in_progress_status,
                &claim.available_status,
                claim.previous_state_id.as_deref(),
                claim.claim_attachment_id.as_deref(),
            ) {
                Ok(ReleaseClaimOutcome::AlreadySettled) => {
                    claim.ticket_settled = true;
                    if let Some(wt) = &claim.worktree {
                        forget_claim_link(paths, &wt.path, &claim);
                    }
                }
                Ok(ReleaseClaimOutcome::Released { restored, restored_to, warnings }) => {
                    claim.ticket_settled = true;
                    if let Some(wt) = &claim.worktree {
                        forget_claim_link(paths, &wt.path, &claim);
                    }
                    if restored {
                        out.released_ticket = true;
                        let where_to = restored_to
                            .as_deref()
                            .map(|status| format!(" to {}", one_line(status)))
                            .unwrap_or_default();
                        out.notices.push(format!(
                            "Returned {} issue {shown_label}{where_to} after Tempest ended before its worktree was ready.",
                            claim.tracker
                        ));
                    }
                    for warning in warnings {
                        out.notices.push(format!(
                            "{} issue {shown_label}: {}",
                            claim.tracker,
                            one_line_error(&warning)
                        ));
                    }
                }
                Err(err) => {
                    out.error = Some(format!(
                        "Could not return interrupted {} issue {shown_label}: {}",
                        claim.tracker,
                        one_line_error(&err)
                    ));
                }
            }
        }
    }

    if claim.is_done() {
        drop_pending_claim(paths, &claim.claim_id);
    } else {
        out.still_pending = true;
        let _ = record_pending_claim(paths, &claim);
    }
    out
}

/// What [`Control::launch_in_host_worktree`] fails with when the worktree is not
/// what it was made as any more.
const NOT_THE_WORKTREE: &str = "not_the_worktree";

/// Drop a launch that is not to be carried out any more. Returns what the user
/// is told.
fn give_up(
    paths: &Paths,
    hosts: &TicketHosts,
    trackers: &Providers,
    launch: &PendingLinearLaunch,
    why: &str,
) -> FailedTicket {
    drop_launch(paths, &launch.worktree_path);
    hosts.forget_launch(&launch.worktree_path);
    launch.abandoned(trackers, format!("Its agent was not started: {why}."))
}

/// Best-effort rollback of a claim when local worktree creation or
/// agent launch fails. Returns any rollback failure messages so callers surface
/// incomplete compensation rather than silently leaving a ticket In Progress.
fn rollback_linear_claim(
    client: &tempest_linear::LinearClient,
    issue_id: &str,
    previous_state_id: Option<&str>,
    claim_attachment_id: Option<&str>,
) -> Vec<String> {
    let tracker = client.tracker();
    let mut errors = Vec::new();
    if let Some(prev_state_id) = previous_state_id
        && let Err(err) = client.update_issue_state(issue_id, prev_state_id)
    {
        let err = one_line_error(&err);
        errors.push(format!("could not restore previous {tracker} status: {err}"));
    }
    if let Some(att_id) = claim_attachment_id
        && let Err(err) = client.delete_attachment(att_id)
    {
        let err = one_line_error(&err);
        errors.push(format!("could not remove {tracker} claim marker: {err}"));
    }
    errors
}

fn append_rollback_errors(
    tracker: IssueTracker,
    base: String,
    rollback_errors: Vec<String>,
) -> String {
    if rollback_errors.is_empty() {
        base
    } else {
        format!(
            "{base} (rollback incomplete: {}; ticket may still be In Progress in {tracker})",
            rollback_errors.join("; ")
        )
    }
}

/// What went wrong with a ticket that is given back because `what` came in its
/// way, if anything did: what is `left` on the host that was at work on it, and
/// that the tracker did not take it back. For `restorable`, see
/// [`FailedTicket::given_back`].
fn failed_in_giving_way(
    id: String,
    tracker: IssueTracker,
    what: String,
    left: Option<String>,
    restorable: bool,
    rollback_errors: Vec<String>,
) -> Option<FailedTicket> {
    let available = restorable && rollback_errors.is_empty();
    let not_given_back = (!rollback_errors.is_empty())
        .then(|| append_rollback_errors(tracker, what, rollback_errors));
    let errors: Vec<String> = left.into_iter().chain(not_given_back).collect();
    (!errors.is_empty()).then(|| FailedTicket::new(id, errors.join("\n"), available))
}

/// A tracker's settings for a repository with automatic pickup turned on or off.
fn with_auto_pickup(
    config: Option<LinearRepoConfig>,
    enabled: bool,
) -> Result<Option<LinearRepoConfig>, String> {
    let config = LinearRepoConfig { auto_pickup: Some(enabled), ..config.unwrap_or_default() };
    config.validate()?;
    Ok(config.normalized())
}

/// RAII guard that releases a ticket from `in_process_claims` when dropped.
struct InProcessClaimGuard {
    claims: Arc<parking_lot::Mutex<HashSet<Ticket>>>,
    ticket: Ticket,
}

impl Drop for InProcessClaimGuard {
    fn drop(&mut self) {
        self.claims.lock().remove(&self.ticket);
    }
}

/// Result of taking back a worktree whose agent could not be started.
enum DiscardOutcome {
    /// The worktree was removed. `kept_branch` is set when its branch could
    /// not be deleted (for instance, because a new commit arrived on it).
    Removed { kept_branch: Option<String> },
    /// The worktree could not be removed (or a live agent is running in it).
    Kept,
}

/// A worktree made for a ticket.
enum TicketWorktree {
    Here(Box<tempest_core::worktree::CreatedWorktree>),
    OnHost(Box<HostTicketWorktree>),
}

impl TicketWorktree {
    fn path(&self) -> &str {
        match self {
            Self::Here(created) => &created.worktree.path,
            Self::OnHost(made) => &made.path,
        }
    }

    /// What the user is told about how it was made.
    fn notice(&self) -> Option<String> {
        match self {
            Self::Here(created) => created.notice(),
            Self::OnHost(made) => (!made.notes.is_empty()).then(|| made.notes.join("\n")),
        }
    }

    /// What tells the clone it was made in, if on a host.
    fn made_from(&self) -> MadeFrom {
        match self {
            Self::Here(_) => MadeFrom::default(),
            Self::OnHost(made) => made.made_from.clone(),
        }
    }

    /// The branch created for this worktree on a host, if known.
    fn branch_name(&self) -> Option<&str> {
        match self {
            Self::Here(_) => None,
            Self::OnHost(made) => made.branch_name(),
        }
    }

    /// Take it back, as its agent is not started.
    fn discard(
        &self,
        paths: &Paths,
        manager: &parking_lot::Mutex<WorktreeManager>,
        hosts: &TicketHosts,
        control: Option<&Control>,
    ) -> DiscardOutcome {
        match self {
            Self::Here(created) => {
                let ok = manager.lock().archive_worktree(&created.worktree.id, true).is_ok();
                if ok {
                    tempest_core::placement::release_worktree(paths, &created.worktree.path);
                    DiscardOutcome::Removed { kept_branch: None }
                } else {
                    DiscardOutcome::Kept
                }
            }
            Self::OnHost(made) => match control.map(|control| hosts.discard(made, control)) {
                Some(Ok(kept_branch)) => DiscardOutcome::Removed { kept_branch },
                Some(Err(_)) | None => DiscardOutcome::Kept,
            },
        }
    }
}

/// Tickets left alone in a poll because no machine that may take them can.
#[derive(Default)]
struct WaitingForSystem {
    /// Why, for each set of systems that was looked for.
    refused: Vec<(Vec<HostOs>, String)>,
    /// The first ticket, and how many there are.
    first: Option<(String, Vec<HostOs>, String)>,
    count: usize,
}

impl WaitingForSystem {
    fn refusal(&self, systems: &[HostOs]) -> Option<String> {
        self.refused.iter().find(|(asked, _)| asked == systems).map(|(_, why)| why.clone())
    }

    fn add(&mut self, ticket: &str, systems: Vec<HostOs>, why: String) {
        self.count += 1;
        if self.first.is_none() {
            self.first = Some((ticket.to_owned(), systems.clone(), why.clone()));
        }
        if self.refusal(&systems).is_none() {
            self.refused.push((systems, why));
        }
    }

    /// What Settings says about them.
    fn message(&self) -> Option<String> {
        let (ticket, systems, why) = self.first.as_ref()?;
        let others = match self.count - 1 {
            0 => String::new(),
            1 => " 1 more ticket is waiting for its system.".to_owned(),
            more => format!(" {more} more tickets are waiting for their systems."),
        };
        Some(format!("{ticket} is only for {}: {why}.{others}", HostOs::names(systems)))
    }
}

struct PickedUpTicket {
    worktree_path: String,
    /// Where it is when it is on a host.
    on_host: Option<KeptOnHost>,
    detail: IssueDetail,
    /// When the ticket was saved as its worktree's, unless that failed.
    linked_at: Option<Instant>,
    /// When any stale PR checkout link at this path was cleared, unless that failed.
    pr_checkout_cleared_at: Option<Instant>,
    tab: Option<PaneTab>,
    first_prompt: Option<String>,
    warning: Option<String>,
}

struct RecoveredLaunch {
    tracker: IssueTracker,
    worktree_path: String,
    on_host: Option<KeptOnHost>,
    issue_label: String,
    issue_title: String,
    tab: PaneTab,
    first_prompt: Option<String>,
    warnings: Vec<String>,
}

struct PollOutcome {
    tracker: IssueTracker,
    repo_id: String,
    repo_path: String,
    repo_name: String,
    move_to_in_progress: bool,
    picked: Vec<PickedUpTicket>,
    recovered: Vec<RecoveredLaunch>,
    /// Worktrees on hosts, by path, whose agents turned out to be running
    /// though no run had got to noting that.
    started_on_hosts: Vec<(String, KeptOnHost)>,
    /// Host clones finished before an earlier Tempest run quit, ready to save
    /// in `hosts.json`.
    adopted_clones: Vec<AdoptedClone>,
    /// Notices produced while settling interrupted claims from an earlier run.
    claim_notices: Vec<String>,
    has_remaining_pending: bool,
    /// Worktrees that wait for an agent no longer, by path, though this check
    /// started none: one runs there already, or the worktree is gone.
    settled: Vec<String>,
    worktrees: Option<Vec<Worktree>>,
    failed_issues: Vec<FailedTicket>,
    /// Which of the tickets that are skipped can be taken, if that was asked.
    available: Option<HashSet<String>>,
    error: Option<String>,
    /// Set when the global agent limit stopped this poll from picking up more.
    waiting: Option<String>,
}

impl AppCore {
    /// Start the process-wide background loop for automatic ticket pickup.
    pub(super) fn start_linear_auto(&mut self, cx: &mut Context<Self>) {
        if !self.live {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, |this, cx| this.poll_linear_auto(cx)).is_err() {
                    break;
                }
            }
        });
        self._tasks.push(task);
    }

    /// Fetch a tracker's teams and their workflow states off the main thread
    /// for Repository Settings status pickers.
    pub(super) fn load_tracker_teams(&mut self, tracker: IssueTracker, cx: &mut Context<Self>) {
        if self.linear_auto.teams_loading[tracker] {
            return;
        }
        self.linear_auto.teams_loading[tracker] = true;
        let client = self.trackers[tracker].client().clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.list_teams().map_err(|err| err.to_string()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.linear_auto.teams_loading[tracker] = false;
                this.linear_auto.teams[tracker] = Some(result);
                cx.notify();
            });
        })
        .detach();
    }

    /// Uppercase identifiers of the tickets currently linked to worktrees of
    /// `repo_id`. A repository that changed its tracker counts those it took
    /// from the one before, and does not take a ticket of the same identifier
    /// while it is still working on one: most likely it is a copy.
    #[cfg(test)]
    pub(super) fn active_ticket_identifiers(&self, repo_id: &str) -> HashSet<String> {
        self.ticket_worktrees(repo_id).into_iter().map(|(_, id)| id).collect()
    }

    /// The worktrees of `repo_id` that are linked to a ticket, by path (each
    /// once), with the ticket's uppercase identifier.
    fn ticket_worktrees(&self, repo_id: &str) -> Vec<(String, String)> {
        let here = self.worktrees.get(repo_id).into_iter().flatten().map(|wt| wt.path.clone());
        let on_hosts = self
            .repos
            .iter()
            .filter(|repo| repo.id == repo_id)
            .flat_map(|repo| self.worktrees_on_hosts(&repo.path));
        let mut seen = HashSet::new();
        here.chain(on_hosts)
            .filter(|path| seen.insert(path.clone()))
            .filter_map(|path| self.linked_ticket_id(&path).map(|id| (path, id)))
            .collect()
    }

    /// The uppercase identifier of the ticket a worktree is linked to.
    fn linked_ticket_id(&self, worktree_path: &str) -> Option<String> {
        Ticket::linked(self.issue_links.get(worktree_path)?).map(|ticket| ticket.id)
    }

    /// How many of a repository's places for tickets are taken, to be shown.
    /// Each worktree linked to a ticket takes one place, even when two have
    /// tickets with the same identifier. As pickup does, this counts a
    /// worktree on a host that is not listed yet while a launch is on record
    /// for it, and counts one that is both listed and on record once.
    pub(super) fn taken_ticket_places(&self, repo: &SourceRepo) -> usize {
        self.taken_ticket_places_in(&repo.id, &repo.path)
    }

    fn taken_ticket_places_in(&self, repo_id: &str, repo_path: &str) -> usize {
        let linked = self.ticket_worktrees(repo_id);
        self.taken_ticket_places_with(repo_path, &linked)
    }

    fn taken_ticket_places_with(&self, repo_path: &str, linked: &[(String, String)]) -> usize {
        let mut taken: HashSet<&str> = linked.iter().map(|(path, _)| path.as_str()).collect();
        let on_record = self.linear_auto.on_record.launches.iter().filter(|launch| {
            is_on_host(&launch.worktree_path)
                && launch.repo_path == repo_path
                && self.is_seen_to(&launch.repo_path, launch.started)
        });
        taken.extend(
            on_record
                .filter(|launch| self.linked_ticket_id(&launch.worktree_path).is_some())
                .map(|launch| launch.worktree_path.as_str()),
        );
        taken.len()
    }

    /// Whether `worktree_path` has a launch on record whose agent is not known
    /// to have started yet, or whose resumed tab is still waiting for its
    /// in-flight poll to reconcile it into the UI.
    pub(super) fn has_unstarted_pending_launch(&self, worktree_path: &str) -> bool {
        self.linear_auto.on_record.has_unstarted(worktree_path)
            || self
                .linear_auto
                .in_flight_recovered_worktrees
                .values()
                .any(|paths| paths.lock().contains(worktree_path))
    }

    /// Whether anything finds out that the worktree of a launch on record is
    /// gone, so that it can count until then. Nothing does without its
    /// repository, or with only an agent to start and pickup off.
    fn is_seen_to(&self, repo_path: &str, started: Option<bool>) -> bool {
        self.repos.iter().any(|repo| repo.path == repo_path)
            && (started != Some(false) || self.auto_pickup_config(repo_path).is_some())
    }

    /// Show the numbers by this reading of the launches on record, unless they
    /// already go by a later one.
    pub(super) fn show_launches_on_record(
        &mut self,
        read: LaunchesOnRecord,
        cx: &mut Context<Self>,
    ) {
        let shown = &mut self.linear_auto.on_record;
        if read.unreadable || read.as_of < shown.as_of {
            return;
        }
        let changed = read.launches != shown.launches;
        *shown = read;
        if changed {
            cx.notify();
        }
    }

    /// The tracker chosen for a repository; Linear when none was.
    pub(super) fn repo_tracker(&self, repo_path: &str) -> IssueTracker {
        self.repo_settings.get(repo_path).map(RepoSettings::tracker).unwrap_or_default()
    }

    /// Whether automatic pickup is switched off for every repository, from the
    /// title bar or Settings.
    pub(super) fn auto_pickup_disabled(&self) -> bool {
        self.config.auto_pickup_disabled == Some(true)
    }

    /// Whether no repository picks up tickets from `tracker` for now, whatever
    /// its own settings say.
    pub(super) fn auto_pickup_paused(&self, tracker: IssueTracker) -> bool {
        self.auto_pickup_disabled() || self.linear_auto.paused[tracker]
    }

    /// Pause or resume automatic pickup from `tracker` across all repositories.
    pub(super) fn set_auto_pickup_paused(
        &mut self,
        tracker: IssueTracker,
        paused: bool,
        cx: &mut Context<Self>,
    ) {
        self.linear_auto.paused[tracker] = paused;
        self.sync_auto_pickup_pauses(cx);
    }

    /// Tell the polls under way which trackers are paused by now, and check
    /// the repositories of those that no longer are at once.
    pub(super) fn sync_auto_pickup_pauses(&mut self, cx: &mut Context<Self>) {
        let mut resumed = Vec::new();
        for tracker in IssueTracker::ALL {
            let paused = self.auto_pickup_paused(tracker);
            let was = self.linear_auto.paused_flag[tracker].swap(paused, Ordering::SeqCst);
            if was && !paused {
                resumed.push(tracker);
            }
        }
        if !resumed.is_empty() {
            let due: Vec<String> = self
                .auto_pickup_repos()
                .filter(|(_, tracker)| resumed.contains(tracker))
                .map(|(repo, _)| repo.path.clone())
                .collect();
            for path in due {
                self.linear_auto.queue_due_now(path, false);
            }
            self.poll_linear_auto(cx);
        }
        cx.notify();
    }

    /// The repositories with automatic pickup on, and the tracker each takes
    /// its tickets from.
    pub(super) fn auto_pickup_repos(&self) -> impl Iterator<Item = (&SourceRepo, IssueTracker)> {
        self.repos.iter().filter_map(|repo| {
            let (tracker, _) = self.repo_settings.get(&repo.path)?.auto_pickup()?;
            Some((repo, tracker))
        })
    }

    /// Sidebar toggle state for `repo_path`'s automatic ticket pickup.
    pub(super) fn linear_auto_toggle_state(&self, repo_path: &str) -> LinearAutoToggleState {
        let tracker = self.repo_tracker(repo_path);
        let Some(cfg) = self.repo_settings.get(repo_path).and_then(|s| s.tracker_config(tracker))
        else {
            return LinearAutoToggleState::Unconfigured;
        };
        if cfg.is_auto_pickup_enabled() {
            let has_error =
                self.linear_auto.status.get(repo_path).is_some_and(RepoPickupStatus::has_errors);
            LinearAutoToggleState::Enabled {
                globally_paused: self.auto_pickup_paused(tracker),
                has_error,
            }
        } else if cfg.is_auto_pickup_configured() {
            LinearAutoToggleState::Disabled
        } else {
            LinearAutoToggleState::Unconfigured
        }
    }

    /// Enable or disable automatic ticket pickup for one repository, from the
    /// tracker it has chosen, and persist the change to `repo-settings.json`
    /// off the main thread.
    pub(super) fn set_repo_linear_auto_pickup(
        &mut self,
        repo_path: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let mut settings = self.repo_settings.get(&repo_path).cloned().unwrap_or_default();
        let config = settings.tracker_config_mut(settings.tracker());
        *config = with_auto_pickup(config.take(), enabled)?;
        self.repo_settings.insert(repo_path.clone(), settings);

        self.cancel_linear_pickup_for_repo(&repo_path);
        if !enabled {
            self.linear_auto.due_now.remove(&repo_path);
        }
        self.trigger_linear_pickup_for_repo(&repo_path, true, cx);
        cx.notify();

        self.persist_repo_linear_auto_pickup(repo_path, enabled, cx);
        Ok(())
    }

    fn persist_repo_linear_auto_pickup(
        &mut self,
        repo_path: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.linear_auto.saving_auto_pickup.contains(&repo_path) {
            self.linear_auto.pending_auto_pickup_save.insert(repo_path, enabled);
            return;
        }
        let Some(manager) = self.manager.clone() else {
            return;
        };
        self.linear_auto.saving_auto_pickup.insert(repo_path.clone());
        cx.spawn(async move |this, cx| {
            let path = repo_path.clone();
            let saved = cx
                .background_executor()
                .spawn(async move {
                    let mut manager = manager.lock();
                    let previous = manager.repo_settings(&path);
                    let mut latest = previous.clone();
                    let config = latest.tracker_config_mut(latest.tracker());
                    match with_auto_pickup(config.take(), enabled) {
                        Ok(changed) => *config = changed,
                        Err(err) => return Err((err, previous)),
                    }
                    manager
                        .save_repo_settings(&path, &latest)
                        .map(|()| latest)
                        .map_err(|err| (err.to_string(), previous))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.linear_auto.saving_auto_pickup.remove(&repo_path);
                if let Some(next_enabled) =
                    this.linear_auto.pending_auto_pickup_save.remove(&repo_path)
                {
                    this.persist_repo_linear_auto_pickup(repo_path, next_enabled, cx);
                    return;
                }
                match saved {
                    Ok(kept) => {
                        let was_enabled = this
                            .repo_settings
                            .get(&repo_path)
                            .is_some_and(|s| s.auto_pickup().is_some());
                        let now_enabled = kept.auto_pickup().is_some();
                        this.repo_settings.insert(repo_path.clone(), kept);
                        if was_enabled != now_enabled {
                            this.cancel_linear_pickup_for_repo(&repo_path);
                            if !now_enabled {
                                this.linear_auto.due_now.remove(&repo_path);
                            }
                            this.trigger_linear_pickup_for_repo(&repo_path, true, cx);
                        }
                        cx.notify();
                    }
                    Err((error, previous)) => {
                        let entry = this.repo_settings.entry(repo_path.clone()).or_default();
                        let tracker = entry.tracker();
                        let config = entry.tracker_config_mut(tracker);
                        let mut restored = config.take().unwrap_or_default();
                        restored.auto_pickup =
                            previous.tracker_config(tracker).and_then(|c| c.auto_pickup);
                        *config = restored.normalized();
                        this.cancel_linear_pickup_for_repo(&repo_path);
                        this.trigger_linear_pickup_for_repo(&repo_path, true, cx);
                        this.show_notice(
                            format!("Could not save repository settings: {error}"),
                            cx,
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Forget a ticket from `locally_claimed` once its tracker has moved it
    /// to a completed/terminal state on archive so an intentionally reopened
    /// ticket can be picked up again.
    pub(super) fn clear_local_claim(&self, link: &LinkedIssue) {
        if let Some(ticket) = Ticket::linked(link) {
            self.linear_auto.locally_claimed.lock().remove(&ticket);
        }
    }

    /// Stop any in-flight pickup batch for `repo_path` before it claims another
    /// ticket (e.g. when its Repository Settings change).
    pub(super) fn cancel_linear_pickup_for_repo(&mut self, repo_path: &str) {
        if let Some(flag) = self.linear_auto.in_flight_cancel.get(repo_path) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    /// Clear any recorded errors and skipped tickets for `repo_path`.
    fn forget_linear_pickup_errors(&mut self, repo_path: &str, cx: &mut Context<Self>) {
        if let Some(status) = self.linear_auto.status.get_mut(repo_path) {
            let had_errors = status.has_errors();
            status.note_errors(None, Vec::new());
            status.skipped.clear();
            if had_errors {
                cx.notify();
            }
        }
    }

    /// Trigger an immediate check for `repo_path` (e.g. after archiving a
    /// worktree, saving Repository Settings, or clicking "Check Now").
    /// When `forget_errors` is true, what went wrong in `repo_path` before is
    /// forgotten first, and no ticket is skipped for it.
    pub(super) fn trigger_linear_pickup_for_repo(
        &mut self,
        repo_path: &str,
        forget_errors: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.repos.iter().find(|r| r.path == repo_path).cloned() else {
            self.linear_auto.due_now.remove(repo_path);
            return;
        };
        let Some((tracker, cfg)) = self.auto_pickup_config(&repo.path) else {
            self.linear_auto.status.remove(repo_path);
            self.linear_auto.due_now.remove(repo_path);
            return;
        };
        if self.auto_pickup_paused(tracker) {
            return;
        }
        if self.linear_auto.in_flight_repos.contains(&repo.path) {
            self.linear_auto.queue_due_now(repo.path, forget_errors);
            return;
        }
        if forget_errors {
            self.forget_linear_pickup_errors(repo_path, cx);
        }
        self.poll_linear_repo(repo, tracker, cfg, cx);
    }

    /// The tracker automatic pickup takes a repository's tickets from, and its
    /// settings there, when it is on.
    fn auto_pickup_config(&self, repo_path: &str) -> Option<(IssueTracker, LinearRepoConfig)> {
        let (tracker, config) = self.repo_settings.get(repo_path)?.auto_pickup()?;
        Some((tracker, config.clone()))
    }

    /// What the settings of a repository, and those of all, add to the prompts
    /// of tickets from `tracker`.
    fn prompt_settings(&self, repo_path: &str, tracker: IssueTracker) -> PromptSettings {
        let settings = self.repo_settings.get(repo_path);
        let config = settings.and_then(|settings| settings.tracker_config(tracker)).cloned();
        let config = config.unwrap_or_default();
        PromptSettings {
            request_pr: config.should_request_pr(),
            everywhere: self.config.auto_pickup_instructions(tracker).map(str::to_owned),
            here: config.extra_prompt,
            vcs: self.repos.iter().find(|repo| repo.path == repo_path).map(|repo| repo.vcs_type),
        }
    }

    /// Whether the agent of a ticket already claimed may be left to start in a
    /// repository, by an earlier run or because it could not be started.
    fn may_have_pending_launches(&self, repo_path: &str) -> bool {
        !self.linear_auto.recovered_on_startup.contains(repo_path)
            || self.linear_auto.has_pending_launches.contains(repo_path)
    }

    /// Poll every enabled repository that is due.
    pub(super) fn poll_linear_auto(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        let repos = self.repos.clone();
        let active_paths: HashSet<String> = repos.iter().map(|r| r.path.clone()).collect();
        self.linear_auto.status.retain(|path, _| active_paths.contains(path));
        self.linear_auto.due_now.retain(|path, _| active_paths.contains(path));
        let skip_now = CooldownClock::now();
        let mut any_due = false;
        for status in self.linear_auto.status.values_mut() {
            any_due |= status.stop_skipping(|ticket| ticket.is_due(skip_now));
        }
        if any_due {
            cx.notify();
        }

        let listed = self.linear_auto.listed_started;
        if listed.is_none_or(|last| now.saturating_duration_since(last) >= POLL_INTERVAL) {
            self.list_started_launches(cx);
        }

        for repo in repos {
            let Some((tracker, cfg)) = self.auto_pickup_config(&repo.path) else {
                self.linear_auto.status.remove(&repo.path);
                self.linear_auto.due_now.remove(&repo.path);
                continue;
            };
            if self.linear_auto.paused[tracker] {
                continue;
            }
            // Switched off, which can be since before Tempest started, only the
            // agents of tickets claimed until then are still seen to.
            if self.auto_pickup_disabled()
                && (!self.may_have_pending_launches(&repo.path)
                    || (self.live && self.host.is_none()))
            {
                continue;
            }
            // Leave `due_now` intact while a batch is already running so
            // completion sees the queued recheck request.
            if self.linear_auto.in_flight_repos.contains(&repo.path) {
                continue;
            }
            let forced = self.linear_auto.due_now.remove(&repo.path);
            let elapsed_due = self
                .linear_auto
                .last_poll
                .get(&repo.path)
                .is_none_or(|last| now.saturating_duration_since(*last) >= POLL_INTERVAL);
            if forced.is_some() || elapsed_due {
                if forced == Some(true) && !self.auto_pickup_paused(tracker) {
                    self.forget_linear_pickup_errors(&repo.path, cx);
                }
                self.poll_linear_repo(repo, tracker, cfg, cx);
            }
        }

        let settled_claims = self.linear_auto.settled_claims;
        if settled_claims.is_none_or(|last| now.saturating_duration_since(last) >= POLL_INTERVAL) {
            self.settle_interrupted_claims(cx);
        }
    }

    /// Settle interrupted claims from `linear-pending-claims.json` whose
    /// repositories are not currently being polled (for example, pickup is off
    /// or paused, the repository is at capacity, or it was removed).
    fn settle_interrupted_claims(&mut self, cx: &mut Context<Self>) {
        if self.linear_auto.settling_claims {
            return;
        }
        self.linear_auto.settling_claims = true;
        let paths = self.paths.clone();
        let trackers = self.trackers.clone();
        let in_flight_claim_ids = self.linear_auto.in_flight_claim_ids.clone();
        let hook_binary = self.hook_binary.clone();
        cx.spawn(async move |this, cx| {
            let background = cx.background_executor().clone();
            let from = paths.clone();
            let claims: Vec<PendingLinearClaim> = background
                .spawn(async move { load_pending_claims(&from).into_values().collect() })
                .await;
            let mcp_binary = hook_binary
                .as_deref()
                .and_then(|hook| Some(hook.parent()?.join("tempest")))
                .filter(|p| p.is_file());
            let mut next_errors = HashMap::new();
            let mut wake_repos = Vec::new();
            let mut batch_notices = Vec::new();
            let mut last_notice_id: Option<super::core::NoticeId> = None;
            for claim in claims {
                let Some(_guard) =
                    InFlightClaimIdGuard::acquire(&in_flight_claim_ids, claim.claim_id.clone())
                else {
                    continue;
                };
                let snapshot = this.update(cx, |this, _| {
                    if this.linear_auto.in_flight_repos.contains(&claim.repo_path) {
                        return None;
                    }
                    let repo_exists = this.repos.iter().any(|r| r.path == claim.repo_path);
                    let manager = repo_exists.then(|| this.manager.clone()).flatten();
                    let core = this.host_runner_pair();
                    let folders = this.host_folders.clone();
                    Some((manager, repo_exists, core, folders))
                });
                let Ok(Some((manager, repo_exists, core, folders))) = snapshot else {
                    continue;
                };
                let paths_bg = paths.clone();
                let trackers_bg = trackers.clone();
                let hook_bg = hook_binary.clone();
                let mcp_bg = mcp_binary.clone();
                let claim_id = claim.claim_id.clone();
                let repo_id = claim.repo_id.clone();
                let repo_path = claim.repo_path.clone();
                let repo_id_bg = repo_id.clone();
                let repo_path_bg = repo_path.clone();
                let res = background
                    .spawn(async move {
                        let local_origin =
                            manager.as_ref().and_then(|mgr| mgr.lock().origin_url(&repo_path_bg));
                        let hc_client = core.as_ref().map(|(client, _)| client.clone());
                        let access = ClaimHostAccess::Direct {
                            core,
                            folders: &folders,
                            local_origin,
                            local_repo: repo_exists.then_some(repo_path_bg),
                        };
                        let settled = settle_one_interrupted_claim(
                            claim,
                            &paths_bg,
                            &trackers_bg,
                            manager.as_ref(),
                            hc_client.as_ref(),
                            &access,
                            hook_bg.as_ref(),
                            mcp_bg.as_ref(),
                        );
                        let refreshed = (settled.worktrees_changed)
                            .then(|| manager.as_ref().map(|mgr| mgr.lock().worktrees(&repo_id_bg)))
                            .flatten();
                        (settled, refreshed)
                    })
                    .await;
                let (settled, refreshed) = res;
                let _ = this.update(cx, |this, cx| {
                    if let Some(worktrees) = refreshed {
                        this.worktrees.insert(repo_id, worktrees);
                    }
                    for adopted in settled.adopted_clones {
                        this.keep_adopted_clone(adopted, cx);
                    }
                    let mut notices = settled.notices;
                    if let Some(error) = settled.error {
                        if this.linear_auto.claim_release_errors.get(&claim_id) != Some(&error) {
                            notices.push(error.clone());
                        }
                        next_errors.insert(claim_id, error);
                    }
                    if !notices.is_empty() {
                        let still_showing = last_notice_id.is_some_and(|id| {
                            this.notice.current().is_some_and(|(_, current)| current == id)
                        });
                        if !still_showing {
                            batch_notices.clear();
                        }
                        batch_notices.extend(notices);
                        this.show_notice(batch_notices.join("\n"), cx);
                        last_notice_id = this.notice.current().map(|(_, id)| id);
                    }
                    if settled.released_ticket {
                        wake_repos.push(repo_path);
                    }
                    cx.notify();
                });
            }
            let _ = this.update(cx, |this, cx| {
                this.linear_auto.claim_release_errors = next_errors;
                this.linear_auto.settling_claims = false;
                this.linear_auto.settled_claims = Some(Instant::now());
                let mut any_due = false;
                for repo_path in wake_repos {
                    if let Some((tracker, _)) = this.auto_pickup_config(&repo_path)
                        && !this.auto_pickup_paused(tracker)
                    {
                        this.linear_auto.queue_due_now(repo_path, false);
                        any_due = true;
                    }
                }
                if any_due {
                    this.poll_linear_auto(cx);
                }
            });
        })
        .detach();
    }

    /// List the worktrees on hosts whose agents an earlier run started without
    /// getting to this. It is not left to a poll of the repository, whose
    /// pickup can be off or paused by now.
    fn list_started_launches(&mut self, cx: &mut Context<Self>) {
        if self.host.is_none() || self.linear_auto.listing_started {
            return;
        }
        self.linear_auto.listing_started = true;
        let paths = self.paths.clone();
        let trackers = self.trackers.clone();
        cx.spawn(async move |this, cx| {
            let background = cx.background_executor().clone();
            let from = paths.clone();
            let started = background.spawn(async move {
                let launches = load_pending_launches(&from).into_values();
                launches.filter(|launch| launch.is_started(&from) == Some(true)).collect::<Vec<_>>()
            });
            let mut unlisted = HashMap::new();
            for launch in started.await {
                let hosts = this.update(cx, |this, _| {
                    let repo = this.repos.iter().find(|repo| repo.path == launch.repo_path)?;
                    Some(this.ticket_hosts(repo, this.manager.clone()?, launch.agent_kind))
                });
                let Ok(Some(hosts)) = hosts else {
                    continue;
                };
                let path = launch.worktree_path.clone();
                let repo_path = launch.repo_path.clone();
                let trackers = trackers.clone();
                let (found, label) = background
                    .spawn(async move {
                        let found = hosts.find(&launch.worktree_path, &launch.made_from);
                        let found = match found {
                            Ok(Found::NotOurs(why)) => {
                                Ok(Found::NotOurs(launch.shown_error(&trackers, &why)))
                            }
                            Err(why) => Err(launch.shown_error(&trackers, &why)),
                            other => other,
                        };
                        let label = match &found {
                            Ok(Found::Kept(_) | Found::Gone) => None,
                            Ok(Found::NotOurs(_)) | Err(_) => Some(launch.shown_label(&trackers)),
                        };
                        (found, label)
                    })
                    .await;
                let over = this.update(cx, |this, cx| {
                    // The repository can have been removed meanwhile.
                    if !this.repos.iter().any(|repo| repo.path == repo_path) {
                        return false;
                    }
                    let (why, over) = match found {
                        Ok(Found::Kept(kept)) => {
                            this.keep_on_host(&path, &kept, cx);
                            cx.notify();
                            return false;
                        }
                        Ok(Found::Gone) => return true,
                        Ok(Found::NotOurs(why)) => (why, true),
                        Err(why) => (why, false),
                    };
                    // Said once, however often it is tried.
                    if this.linear_auto.unlisted.get(&path) != Some(&why) {
                        let label = one_line(label.as_deref().unwrap_or_default());
                        this.show_notice(
                            format!("Could not list the worktree of {label}: {why}."),
                            cx,
                        );
                    }
                    unlisted.insert(path.clone(), why);
                    over
                });
                if over.unwrap_or(false) {
                    let paths = paths.clone();
                    let left = background.spawn(async move {
                        forget_started_launch(&paths, &path);
                        LaunchesOnRecord::read(&paths)
                    });
                    let left = left.await;
                    let _ = this.update(cx, |this, cx| this.show_launches_on_record(left, cx));
                }
            }
            let _ = this.update(cx, |this, _| {
                this.linear_auto.unlisted = unlisted;
                this.linear_auto.listing_started = false;
                this.linear_auto.listed_started = Some(Instant::now());
            });
        })
        .detach();
    }

    /// Poll its tracker for one repository and pick up available tickets up to its
    /// configured concurrency cap.
    pub(super) fn poll_linear_repo(
        &mut self,
        repo: SourceRepo,
        tracker: IssueTracker,
        linear_cfg: LinearRepoConfig,
        cx: &mut Context<Self>,
    ) {
        if self.linear_auto.in_flight_repos.contains(&repo.path) {
            return;
        }
        let Some(manager) = self.manager.clone() else {
            return;
        };
        let now = Instant::now();
        let linked = self.ticket_worktrees(&repo.id);
        let active_links: HashSet<String> = linked.iter().map(|(_, id)| id.clone()).collect();
        let active_worktrees = linked.len();
        let max_concurrent = linear_cfg.effective_max_concurrent();
        let global_cap =
            tempest_core::fan_out::effective_agent_cap(self.config.max_concurrent_agents);
        let active_agents = self.active_agent_count();
        let taken_places = self.taken_ticket_places_with(&repo.path, &linked);
        let status = self.linear_auto.status.entry(repo.path.clone()).or_default();
        status.active_count = taken_places;
        status.max_concurrent = max_concurrent;
        let skip_now = CooldownClock::now();
        if status.stop_skipping(|ticket| ticket.is_due(skip_now) || ticket.is_begun_in(&linked)) {
            cx.notify();
        }
        let skipped_ids: HashSet<String> =
            status.skipped.iter().map(|skipped| skipped.ticket.id.clone()).collect();

        let needs_pending_check = self.may_have_pending_launches(&repo.path);

        // Switched off, no ticket is moved, and what is only left to start does
        // not go by these settings.
        if !self.auto_pickup_disabled()
            && let Err(err) = linear_cfg.validate()
        {
            let status = self.linear_auto.status.entry(repo.path.clone()).or_default();
            let changed = status.note_errors(Some(err.clone()), Vec::new());
            status.last_checked_ms = Some(now_ms());
            self.linear_auto.last_poll.insert(repo.path, Instant::now());
            if changed {
                self.show_notice(
                    format!("{tracker} auto-pickup for {}: {err}", one_line(&repo.name)),
                    cx,
                );
            }
            cx.notify();
            return;
        }

        if active_worktrees >= max_concurrent && !needs_pending_check {
            let status = self.linear_auto.status.entry(repo.path.clone()).or_default();
            status.last_checked_ms = Some(now_ms());
            if status.check_error.is_some() {
                cx.notify();
            }
            status.note_errors(None, Vec::new());
            status.waiting = None;
            self.linear_auto.last_poll.insert(repo.path, Instant::now());
            return;
        }

        if self.live && self.host.is_none() {
            let err = format!(
                "Automatic {tracker} ticket pickup requires herdr-core (hc) so agents can run in the background."
            );
            let status = self.linear_auto.status.entry(repo.path.clone()).or_default();
            let changed = status.note_errors(Some(err.clone()), Vec::new());
            status.last_checked_ms = Some(now_ms());
            self.linear_auto.last_poll.insert(repo.path, Instant::now());
            if changed {
                self.show_notice(err, cx);
            }
            cx.notify();
            return;
        }

        let reserved_by_others: usize = self.linear_auto.in_flight_slots.values().sum();
        let global_room =
            global_cap.saturating_sub(active_agents.saturating_add(reserved_by_others));
        let repo_room = if self.auto_pickup_disabled() {
            0
        } else {
            max_concurrent.saturating_sub(active_worktrees)
        };
        let slots = repo_room.min(global_room);
        // The global limit on active agents, not this repository's own cap,
        // is what keeps pickup from starting another agent.
        let cap_wait = (repo_room > 0 && global_room == 0).then(|| {
            agent_cap_wait_message(active_agents.saturating_add(reserved_by_others), global_cap)
        });
        if slots == 0 {
            if repo_room > 0 && reserved_by_others > 0 && active_agents < global_cap {
                // Blocked only because another repository's in-flight poll
                // reserved the remaining global slot(s). Queue this repository
                // to run as soon as that poll releases its unused reservation
                // instead of stamping `last_poll` and starving it for a minute.
                self.linear_auto.queue_due_now(repo.path, false);
                return;
            }
            if !needs_pending_check {
                let status = self.linear_auto.status.entry(repo.path.clone()).or_default();
                status.last_checked_ms = Some(now_ms());
                let changed = status.waiting != cap_wait || status.check_error.is_some();
                status.note_errors(None, Vec::new());
                status.waiting = cap_wait;
                self.linear_auto.last_poll.insert(repo.path, Instant::now());
                if changed {
                    cx.notify();
                }
                return;
            }
        }

        let agent_kind = linear_cfg.agent.unwrap_or_else(|| {
            self.config.default_pane_kind.and_then(agent_kind_for_pane).unwrap_or(AgentKind::Claude)
        });

        let locally_claimed = self.linear_auto.locally_claimed.clone();
        let in_process_claims = self.linear_auto.in_process_claims.clone();
        let in_flight_claim_ids = self.linear_auto.in_flight_claim_ids.clone();
        let instance_id = self.linear_auto.instance_id.clone();
        let claim_verify_delay = self.linear_auto.claim_verify_delay;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let paused_flag = self.linear_auto.paused_flag[tracker].clone();
        let max_concurrent_agents = self.config.max_concurrent_agents;
        // A launch left over can be from the tracker the repository used before.
        let prompt_settings = PerTracker {
            linear: self.prompt_settings(&repo.path, IssueTracker::Linear),
            ptrack: self.prompt_settings(&repo.path, IssueTracker::Ptrack),
        };

        let in_flight_recovered = Arc::new(parking_lot::Mutex::new(HashSet::new()));
        self.linear_auto.in_flight_repos.insert(repo.path.clone());
        self.linear_auto.in_flight_slots.insert(repo.path.clone(), slots);
        self.linear_auto.in_flight_cancel.insert(repo.path.clone(), cancel_flag.clone());
        self.linear_auto
            .in_flight_recovered_worktrees
            .insert(repo.path.clone(), in_flight_recovered.clone());
        self.linear_auto.last_poll.insert(repo.path.clone(), now);

        let trackers = self.trackers.clone();
        let host = self.host.clone();
        let paths = self.paths.clone();
        let hook_binary = self.hook_binary.clone();

        cx.spawn(async move |this, cx| {
            let records = paths.clone();
            // Read before the hosts' worktrees are: a record goes once its
            // worktree is among those, so it is in one or the other.
            let from = paths.clone();
            let (launches, launches_unreadable) = cx
                .background_executor()
                .spawn(async move {
                    match read_pending_launches(&from) {
                        Ok(file) => {
                            let with_state = file
                                .launches
                                .into_values()
                                .map(|launch| (launch.is_started(&from), launch))
                                .collect::<Vec<_>>();
                            (with_state, false)
                        }
                        Err(_) => (Vec::new(), true),
                    }
                })
                .await;
            let Ok(ticket_hosts) = this.update(cx, |this, _| {
                let hosts = this.ticket_hosts(&repo, manager.clone(), agent_kind);
                let counted = launches.iter().filter(|(started, launch)| {
                    is_on_host(&launch.worktree_path)
                        && this.is_seen_to(&launch.repo_path, *started)
                });
                hosts.count_launches(counted.map(|(_, launch)| {
                    (launch.worktree_path.clone(), launch.repo_path == repo.path)
                }));
                hosts
            }) else {
                return;
            };
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let move_to_in_progress = linear_cfg.should_move_to_in_progress();
                    let available_status = linear_cfg.effective_available_status().to_owned();
                    let in_progress_status = linear_cfg.effective_in_progress_status().to_owned();
                    let client = trackers[tracker].client();
                    let mcp_binary = hook_binary
                        .as_deref()
                        .and_then(|hook| Some(hook.parent()?.join("tempest")))
                        .filter(|p| p.is_file());

                    let save_images = |path: &str, agent: AgentKind, images: DownloadedImages| {
                        let attached_only = agent.sees_attached_images_only();
                        if is_on_host(path) {
                            ticket_hosts.save_images(path, images, attached_only)
                        } else {
                            images.save(Path::new(path), attached_only)
                        }
                    };

                    let mut failed_issues = Vec::new();
                    let mut recovered = Vec::new();
                    let mut started_on_hosts = Vec::new();
                    let mut adopted_clones = Vec::new();
                    let mut claim_notices = Vec::new();
                    let mut settled = Vec::new();
                    let mut has_remaining_pending = launches_unreadable;
                    let mut local_worktrees_changed = false;

                    // Settle any interrupted claims for this repository from an
                    // earlier run before checking available issues, so returned
                    // tickets can be picked up again in this same poll.
                    let interrupted_claims: Vec<PendingLinearClaim> = load_pending_claims(&paths)
                        .into_values()
                        .filter(|claim| claim.repo_path == repo.path)
                        .collect();
                    let hc_client = host.as_ref().map(|h| h.client().clone());
                    let host_access = ClaimHostAccess::TicketHosts(&ticket_hosts);
                    for claim in interrupted_claims {
                        let Some(_claim_guard) = InFlightClaimIdGuard::acquire(
                            &in_flight_claim_ids,
                            claim.claim_id.clone(),
                        ) else {
                            continue;
                        };
                        let claim_tracker = claim.tracker;
                        let issue_label = claim.issue_label.clone();
                        let res = settle_one_interrupted_claim(
                            claim,
                            &paths,
                            &trackers,
                            Some(&manager),
                            hc_client.as_ref(),
                            &host_access,
                            hook_binary.as_ref(),
                            mcp_binary.as_ref(),
                        );
                        adopted_clones.extend(res.adopted_clones);
                        claim_notices.extend(res.notices);
                        local_worktrees_changed |= res.worktrees_changed;
                        has_remaining_pending |= res.still_pending;
                        if let Some(error) = res.error {
                            let mut ticket = FailedTicket::new(
                                issue_label.to_ascii_uppercase(),
                                error,
                                false,
                            );
                            ticket.shown_id =
                                shown_claim_label(&trackers, claim_tracker, &issue_label)
                                    .to_ascii_uppercase();
                            failed_issues.push(ticket);
                        }
                    }

                    // Recover any worktrees created before a crash/restart whose
                    // agent launch never completed (`linear-pending-launches.json`).
                    let pending_for_repo = launches
                        .into_iter()
                        .map(|(_, entry)| entry)
                        .filter(|entry| entry.repo_path == repo.path);
                    for mut entry in pending_for_repo {
                        match entry.is_started(&paths) {
                            Some(false) => {}
                            // Left to `list_started_launches`.
                            Some(true) => continue,
                            None => {
                                has_remaining_pending = true;
                                continue;
                            }
                        }
                        let there = is_on_host(&entry.worktree_path);
                        let (exists, mut on_host) = if there {
                            match ticket_hosts.find(&entry.worktree_path, &entry.made_from) {
                                Ok(Found::Kept(kept)) => (true, Some(kept)),
                                Ok(Found::Gone) => (false, None),
                                Ok(Found::NotOurs(why)) => {
                                    let told =
                                        give_up(&paths, &ticket_hosts, &trackers, &entry, &why);
                                    failed_issues.push(told);
                                    continue;
                                }
                                Err(why) => {
                                    has_remaining_pending = true;
                                    failed_issues.push(entry.failed(
                                        &trackers,
                                        format!("Could not resume pending agent: {why}"),
                                    ));
                                    continue;
                                }
                            }
                        } else {
                            (Path::new(&entry.worktree_path).exists(), None)
                        };
                        if !exists {
                            drop_launch(&paths, &entry.worktree_path);
                            ticket_hosts.forget_launch(&entry.worktree_path);
                            settled.push(entry.worktree_path);
                            continue;
                        }
                        let get_images = |entry: &mut PendingLinearLaunch| {
                            let (path, agent) = (entry.worktree_path.clone(), entry.agent_kind);
                            let made_from = entry.made_from.clone();
                            entry.get_images_again(&paths, &trackers, &prompt_settings, |images| {
                                // Getting them took a while.
                                let refused = if there {
                                    ticket_hosts.not_to_start_at(&path, &made_from)
                                } else if manager.lock().is_worktree_at(&repo.id, &path) {
                                    Ok(None)
                                } else {
                                    Ok(Some("its worktree is no longer there".to_owned()))
                                };
                                match refused {
                                    Ok(None) => Ok(save_images(&path, agent, images)),
                                    Ok(Some(why)) => Ok(images.unsaved(&why)),
                                    Err(why) => Err(images.unsaved(&why)),
                                }
                            })
                        };
                        if let Some(session_host) = &host {
                            let caller = Caller {
                                agent_id: None,
                                worktree_path: Some(entry.worktree_path.clone()),
                                cwd: entry.worktree_path.clone(),
                                hc_terminal: None,
                                host: None,
                            };
                            let mut control = Control::new(
                                session_host.client().clone(),
                                paths.clone(),
                                caller,
                            );
                            control.hook_binary = hook_binary.clone();
                            control.mcp_binary = mcp_binary.clone();
                            control.mcp_hint = mcp_binary.is_some();
                            control.host_env = host_env(&entry.worktree_path);
                            let running = if there {
                                control.has_live_agent_in_host_worktree(&entry.worktree_path)
                            } else {
                                control.has_live_local_agent_in_worktree(&entry.worktree_path)
                            };
                            match running {
                                Ok(true) => {
                                    entry.note_started(&paths);
                                    settled.push(entry.worktree_path.clone());
                                    started_on_hosts
                                        .extend(on_host.map(|kept| (entry.worktree_path, kept)));
                                    continue;
                                }
                                Err(err) => {
                                    has_remaining_pending = true;
                                    failed_issues.push(entry.failed(
                                        &trackers,
                                        format!("Could not verify pending agent: {}", err.message),
                                    ));
                                    continue;
                                }
                                Ok(false) => {}
                            }
                            if !entry.answers_cleaned {
                                let told = give_up(
                                    &paths,
                                    &ticket_hosts,
                                    &trackers,
                                    &entry,
                                    "its saved launch came from an older version of Tempest and \
                                     was not resumed automatically",
                                );
                                failed_issues.push(told);
                                continue;
                            }
                            let refused = match &on_host {
                                Some(KeptOnHost { repo, remote, .. }) => ticket_hosts
                                    .not_to_start_in(repo, remote.as_deref(), &entry.made_from),
                                None => Ok(None),
                            };
                            match refused {
                                Ok(None) => {}
                                Ok(Some(why)) => {
                                    let told =
                                        give_up(&paths, &ticket_hosts, &trackers, &entry, &why);
                                    failed_issues.push(told);
                                    continue;
                                }
                                Err(why) => {
                                    has_remaining_pending = true;
                                    failed_issues.push(entry.failed(
                                        &trackers,
                                        format!("Could not resume pending agent: {why}"),
                                    ));
                                    continue;
                                }
                            }
                            let client_for_cap = session_host.client().clone();
                            let paths_for_cap = paths.clone();
                            let repo_path_for_cap = repo.path.clone();
                            let Ok(mut res) = reserve_agent_slots(
                                &paths,
                                1,
                                max_concurrent_agents,
                                move || {
                                    let caller = Caller {
                                        agent_id: None,
                                        worktree_path: None,
                                        cwd: repo_path_for_cap.clone(),
                                        hc_terminal: None,
                                        host: None,
                                    };
                                    let control = Control::new(
                                        client_for_cap.clone(),
                                        paths_for_cap.clone(),
                                        caller,
                                    );
                                    control.active_agent_count().map_err(|err| err.message)
                                },
                            ) else {
                                has_remaining_pending = true;
                                continue;
                            };
                            let (path, made_from) =
                                (entry.worktree_path.clone(), entry.made_from.clone());
                            let unreachable =
                                |why| ControlError::new(503, "host_unreachable", why);
                            // To be asked right before anything is run there:
                            // waiting for a slot, the prepare script and
                            // preparing the launch each take a while.
                            let may_start =
                                |path: &str| match ticket_hosts.not_to_start_at(path, &made_from) {
                                    Ok(None) => Ok(()),
                                    Ok(Some(why)) => {
                                        Err(ControlError::new(409, NOT_THE_WORKTREE, why))
                                    }
                                    Err(why) => Err(unreachable(why)),
                                };
                            let mut notes = Vec::new();
                            let prepare_from_disk = !entry.unprepared;
                            let prepared = if entry.unprepared {
                                match &mut on_host {
                                    Some(kept) => may_start(&path).and_then(|()| {
                                        let run = || ticket_hosts.prepare(&path, true);
                                        entry.prepare(&paths, &trackers, run).map_err(unreachable)?;
                                        notes.extend(
                                            ticket_hosts
                                                .list_again(&path, kept)
                                                .map(|warning| entry.shown_error(&trackers, &warning)),
                                        );
                                        Ok(())
                                    }),
                                    None => {
                                        if !manager.lock().is_worktree_at(&repo.id, &path) {
                                            Err(ControlError::new(
                                                409,
                                                NOT_THE_WORKTREE,
                                                "its worktree is no longer there".to_owned(),
                                            ))
                                        } else {
                                            let jj_bookmark = entry.jj_bookmark.clone();
                                            let run = || {
                                                prepare_here(
                                                    &paths,
                                                    &manager,
                                                    &repo.path,
                                                    &path,
                                                    jj_bookmark.as_deref(),
                                                    true,
                                                )
                                            };
                                            entry
                                                .prepare(&paths, &trackers, run)
                                                .map_err(unreachable)
                                        }
                                    }
                                }
                            } else {
                                Ok(())
                            };
                            let launched = prepared.and_then(|()| {
                                let rebuilt = get_images(&mut entry);
                                let prompt = entry.shown_prompt(&trackers, rebuilt);
                                let params = LaunchAgentParams {
                                    agent: Some(entry.agent_kind),
                                    prompt: Some(prompt),
                                    worktree: Some(path.clone()),
                                    cwd_fallback: None,
                                    model: None,
                                    effort: None,
                                    plan_mode: false,
                                    label: None,
                                    focus: false,
                                    from_agent_id: None,
                                    no_header: true,
                                    ..Default::default()
                                };
                                if there {
                                    control.launch_in_host_worktree(&path, params, &may_start)
                                } else {
                                    control.launch(params)
                                }
                            });
                            match launched {
                                Ok(launched) => {
                                    res.consume_one();
                                    in_flight_recovered
                                        .lock()
                                        .insert(entry.worktree_path.clone());
                                    entry.note_started(&paths);
                                    let mut tab = default_worktree_tab(Some(
                                        entry.agent_kind.to_pane_tab_kind(),
                                    ));
                                    tab.terminal_id = Some(launched.id);
                                    tab.reattach = true;
                                    let issue_label = entry.shown_label(&trackers);
                                    let issue_title = entry.shown_title(&trackers);
                                    notes.extend(
                                        entry.shown_prepare_warning(&trackers, prepare_from_disk),
                                    );
                                    notes.extend(
                                        entry
                                            .images_warning
                                            .as_deref()
                                            .map(|warning| entry.shown_error(&trackers, warning)),
                                    );
                                    recovered.push(RecoveredLaunch {
                                        tracker: entry.tracker,
                                        worktree_path: entry.worktree_path,
                                        on_host,
                                        issue_label,
                                        issue_title,
                                        tab,
                                        first_prompt: None,
                                        warnings: notes,
                                    });
                                }
                                Err(err) if err.code == NOT_THE_WORKTREE => {
                                    let told = give_up(
                                        &paths,
                                        &ticket_hosts,
                                        &trackers,
                                        &entry,
                                        &err.message,
                                    );
                                    failed_issues.push(told);
                                }
                                Err(err) => {
                                    has_remaining_pending = true;
                                    failed_issues.push(entry.failed(
                                        &trackers,
                                        format!("Could not resume pending agent: {}", err.message),
                                    ));
                                }
                            }
                        } else {
                            // Test harness (`live == false`): seed the recovered tab
                            // and clear the durable pending entry.
                            if !entry.answers_cleaned {
                                let told = give_up(
                                    &paths,
                                    &ticket_hosts,
                                    &trackers,
                                    &entry,
                                    "its saved launch came from an older version of Tempest and \
                                     was not resumed automatically",
                                );
                                failed_issues.push(told);
                                continue;
                            }
                            let prepare_from_disk = !(entry.unprepared && !there);
                            if entry.unprepared && !there {
                                if !manager.lock().is_worktree_at(&repo.id, &entry.worktree_path) {
                                    let told = give_up(
                                        &paths,
                                        &ticket_hosts,
                                        &trackers,
                                        &entry,
                                        "its worktree is no longer there",
                                    );
                                    failed_issues.push(told);
                                    continue;
                                }
                                let wt_path = entry.worktree_path.clone();
                                let jj_bookmark = entry.jj_bookmark.clone();
                                let _ = entry.prepare(&paths, &trackers, || {
                                    prepare_here(
                                        &paths,
                                        &manager,
                                        &repo.path,
                                        &wt_path,
                                        jj_bookmark.as_deref(),
                                        true,
                                    )
                                });
                            }
                            let rebuilt = get_images(&mut entry);
                            in_flight_recovered.lock().insert(entry.worktree_path.clone());
                            drop_launch(&paths, &entry.worktree_path);
                            let tab =
                                default_worktree_tab(Some(entry.agent_kind.to_pane_tab_kind()));
                            let issue_label = entry.shown_label(&trackers);
                            let issue_title = entry.shown_title(&trackers);
                            let prompt = entry.shown_prompt(&trackers, rebuilt);
                            let mut warnings: Vec<String> = entry
                                .shown_prepare_warning(&trackers, prepare_from_disk)
                                .into_iter()
                                .collect();
                            warnings.extend(
                                entry
                                    .images_warning
                                    .as_deref()
                                    .map(|warning| entry.shown_error(&trackers, warning)),
                            );
                            recovered.push(RecoveredLaunch {
                                tracker: entry.tracker,
                                worktree_path: entry.worktree_path,
                                on_host,
                                issue_label,
                                issue_title,
                                tab,
                                first_prompt: Some(prompt),
                                warnings,
                            });
                        }
                    }

                    // If we only ran to check/recover pending launches (repository
                    // already at capacity or global cap full), skip polling the tracker.
                    if slots == 0 {
                        let worktrees =
                            local_worktrees_changed.then(|| manager.lock().worktrees(&repo.id));
                        return PollOutcome {
                            tracker,
                            repo_id: repo.id,
                            repo_path: repo.path,
                            repo_name: repo.name,
                            move_to_in_progress,
                            picked: Vec::new(),
                            recovered,
                            started_on_hosts,
                            adopted_clones,
                            claim_notices,
                            has_remaining_pending,
                            settled,
                            worktrees,
                            failed_issues,
                            available: None,
                            error: None,
                            waiting: cap_wait,
                        };
                    }

                    // The tickets found are claimed, and given back if need be,
                    // on the server they were found on.
                    let found = client.on_connected_server().and_then(|client| {
                        let issues = client.find_available_issues(&linear_cfg)?;
                        Ok((client, issues))
                    });
                    let (client, candidates) = match found {
                        Ok(found) => found,
                        Err(LinearError::NotConnected(_)) => {
                            let worktrees =
                                local_worktrees_changed.then(|| manager.lock().worktrees(&repo.id));
                            return PollOutcome {
                                tracker,
                                repo_id: repo.id,
                                repo_path: repo.path,
                                repo_name: repo.name,
                                move_to_in_progress,
                                picked: Vec::new(),
                                recovered,
                                started_on_hosts,
                                adopted_clones,
                                claim_notices,
                                has_remaining_pending,
                                settled,
                                worktrees,
                                failed_issues,
                                available: None,
                                error: Some(format!(
                                    "Not connected to {tracker}. Connect in Settings → {tracker}."
                                )),
                                waiting: None,
                            };
                        }
                        Err(err) => {
                            let worktrees =
                                local_worktrees_changed.then(|| manager.lock().worktrees(&repo.id));
                            return PollOutcome {
                                tracker,
                                repo_id: repo.id,
                                repo_path: repo.path,
                                repo_name: repo.name,
                                move_to_in_progress,
                                picked: Vec::new(),
                                recovered,
                                started_on_hosts,
                                adopted_clones,
                                claim_notices,
                                has_remaining_pending,
                                settled,
                                worktrees,
                                failed_issues,
                                available: None,
                                error: Some(one_line_error(&err)),
                                waiting: None,
                            };
                        }
                    };

                    // Helper to collect live ticket links from `issue-links.json`,
                    // keyed by canonicalized local path or exact `ssh://` host
                    // path (so single- and double-slash remote paths stay
                    // distinct), ignoring stale links whose worktree directories
                    // were deleted outside Tempest.
                    #[derive(PartialEq, Eq, Hash)]
                    enum LinkPath {
                        Here(PathBuf),
                        OnHost(String),
                    }
                    let link_key = |p: &str| {
                        if is_on_host(p) {
                            LinkPath::OnHost(p.to_owned())
                        } else {
                            LinkPath::Here(
                                std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)),
                            )
                        }
                    };
                    let load_live_disk_links = || -> HashMap<LinkPath, Ticket> {
                        IssueLinkStore::load(&paths)
                            .all()
                            .iter()
                            .filter(|(wt_path, _)| {
                                if is_on_host(wt_path) {
                                    ticket_hosts.keeps(wt_path)
                                } else {
                                    Path::new(wt_path).exists()
                                }
                            })
                            .filter_map(|(wt_path, link)| {
                                Some((link_key(wt_path), Ticket::linked(link)?))
                            })
                            .collect()
                    };

                    // Identifiers not to take: those linked in the same place, and
                    // any this repository is working on, most likely as a copy.
                    // Another repository's ticket from elsewhere is not this one,
                    // whatever its identifier.
                    let server =
                        candidates.first().and_then(|first| ticket_server(tracker, &first.url));
                    let taken_ids = |links: &HashMap<LinkPath, Ticket>, own: &[String]| {
                        let here = own.iter().filter_map(|path| links.get(&link_key(path)));
                        links
                            .values()
                            .filter(|link| link.tracker == tracker && link.server == server)
                            .chain(here)
                            .map(|link| link.id.clone())
                            .collect::<HashSet<_>>()
                    };
                    // The repository's worktrees, here and on hosts.
                    let own_paths = |here: &[Worktree]| -> Vec<String> {
                        let here = here.iter().map(|wt| wt.path.clone());
                        here.chain(ticket_hosts.own_worktrees()).collect()
                    };
                    let taken_places = |links: &HashMap<LinkPath, Ticket>, own: &[String]| {
                        own.iter()
                            .map(|path| link_key(path))
                            .filter(|key| links.contains_key(key))
                            .collect::<HashSet<_>>()
                            .len()
                    };
                    let mut known_ids = active_links;
                    known_ids.extend(taken_ids(&load_live_disk_links(), &[]));

                    let available = candidates
                        .iter()
                        .map(|candidate| candidate.identifier.to_ascii_uppercase())
                        .filter(|id| skipped_ids.contains(id))
                        .collect();

                    let mut picked = Vec::new();
                    let mut bad_teams: HashSet<String> = HashSet::new();
                    let mut fatal_error = None;
                    let mut cap_wait = None;
                    let mut system_wait = WaitingForSystem::default();
                    // A launch could not be put on record. The next one could
                    // not be either, so no other ticket is taken.
                    let mut cannot_record = false;
                    // Pickup was switched off or paused, or the repository's
                    // settings changed.
                    let stopped = || {
                        cancel_flag.load(Ordering::SeqCst) || paused_flag.load(Ordering::SeqCst)
                    };

                    for candidate in candidates {
                        if picked.len() >= slots || cannot_record || stopped() {
                            break;
                        }
                        let team_upper = candidate.team.key.to_ascii_uppercase();
                        if bad_teams.contains(&team_upper) {
                            continue;
                        }
                        let id_upper = candidate.identifier.to_ascii_uppercase();
                        if known_ids.contains(&id_upper) || skipped_ids.contains(&id_upper) {
                            continue;
                        }

                        // Atomically claim this identifier across all repositories
                        // in this Tempest process (and check `locally_claimed`
                        // under lock when In Progress transitions are disabled).
                        let ticket = Ticket::new(tracker, &id_upper, &candidate.url);
                        let _in_process_guard = {
                            if !move_to_in_progress && locally_claimed.lock().contains(&ticket) {
                                continue;
                            }
                            let mut active_claims = in_process_claims.lock();
                            if !active_claims.insert(ticket.clone()) {
                                continue;
                            }
                            InProcessClaimGuard {
                                claims: in_process_claims.clone(),
                                ticket: ticket.clone(),
                            }
                        };

                        // Re-check this repository's live worktree count on disk so
                        // worktrees created concurrently via CLI/MCP or manually
                        // never push automatic pickup over `max_concurrent`.
                        let live_links = load_live_disk_links();
                        let own = own_paths(&manager.lock().current_worktrees(&repo.id));
                        known_ids.extend(taken_ids(&live_links, &own));
                        if known_ids.contains(&id_upper) {
                            continue;
                        }
                        if taken_places(&live_links, &own) >= max_concurrent {
                            break;
                        }

                        // A ticket for a system this Mac does not run needs a
                        // host that does. Without one it is left unclaimed,
                        // for another Tempest or a later poll. One this Mac
                        // can run stays here while this Mac has room, or goes
                        // to a host with room when this Mac is busy.
                        let labels = candidate.labels.nodes.iter().map(|l| l.name.as_str());
                        let systems = HostOs::asked_for(labels);
                        let place = if runs_here(&systems) {
                            ticket_hosts.place_or_here(&systems)
                        } else {
                            let placed = match system_wait.refusal(&systems) {
                                Some(why) => Err(why),
                                None => ticket_hosts.place(&systems),
                            };
                            match placed {
                                Ok(place) => TicketTarget::Host(place),
                                Err(why) => {
                                    system_wait.add(&id_upper, systems, why);
                                    continue;
                                }
                            }
                        };

                        // In live mode, reserve a cross-process global agent slot
                        // before claiming the ticket so concurrent Fan-Out or CLI
                        // launches cannot exceed `max_concurrent_agents`.
                        let mut slot_reservation = if let Some(session_host) = &host {
                            let client = session_host.client().clone();
                            let paths_clone = paths.clone();
                            let repo_path_clone = repo.path.clone();
                            match reserve_agent_slots(
                                &paths,
                                1,
                                max_concurrent_agents,
                                move || {
                                    let caller = Caller {
                                        agent_id: None,
                                        worktree_path: None,
                                        cwd: repo_path_clone.clone(),
                                        hc_terminal: None,
                                        host: None,
                                    };
                                    let control = Control::new(
                                        client.clone(),
                                        paths_clone.clone(),
                                        caller,
                                    );
                                    control.active_agent_count().map_err(|err| err.message)
                                },
                            ) {
                                Ok(guard) => Some(guard),
                                Err(tempest_core::fan_out::FanOutError::GlobalCapExceeded {
                                    running,
                                    cap,
                                    ..
                                }) => {
                                    cap_wait = Some(agent_cap_wait_message(running, cap));
                                    break;
                                }
                                Err(_) => break,
                            }
                        } else {
                            None
                        };

                        // Finding a host and a free slot can take a while.
                        if stopped() {
                            break;
                        }

                        // Claim in the tracker FIRST (when enabled) using our unique
                        // instance + claim ID attachment and post-write verify so
                        // competing Tempest instances never both claim the same ticket.
                        // Record the claim on disk beforehand so quitting during
                        // claim verification, image download, host cloning, or
                        // worktree creation cleanly returns the ticket on restart.
                        let target_status =
                            move_to_in_progress.then_some(in_progress_status.as_str());
                        let claim_id = uuid::Uuid::new_v4().to_string();
                        let _claim_id_guard = InFlightClaimIdGuard::acquire(
                            &in_flight_claim_ids,
                            claim_id.clone(),
                        );
                        let mut pending_claim = PendingLinearClaim {
                            claim_id: claim_id.clone(),
                            tracker,
                            repo_id: repo.id.clone(),
                            repo_path: repo.path.clone(),
                            issue_id: candidate.id.clone(),
                            issue_label: candidate.identifier.clone(),
                            issue_url: candidate.url.clone(),
                            confirmed: false,
                            moved: false,
                            available_status: available_status.clone(),
                            in_progress_status: in_progress_status.clone(),
                            previous_state_id: None,
                            claim_attachment_id: None,
                            ticket_settled: !move_to_in_progress,
                            clones: Vec::new(),
                            worktree: None,
                        };
                        if let Err(error) = record_pending_claim(&paths, &pending_claim) {
                            let folder = paths.root().display();
                            let why = format!(
                                "Could not start agent: Tempest could not save the claim in \
                                 {folder}: {error}"
                            );
                            failed_issues.push(FailedTicket::new(id_upper, why, true));
                            break;
                        }
                        let (
                            issue,
                            moved,
                            restorable,
                            previous_state_id,
                            claim_attachment_id,
                            comments_warning,
                        ) = match client.claim_issue_for_worktree_unless(
                            &candidate.identifier,
                            &available_status,
                            target_status,
                            &instance_id,
                            &claim_id,
                            claim_verify_delay,
                            stopped,
                        ) {
                            Ok(ClaimOutcome::Claimed {
                                issue,
                                moved,
                                previous_state_id,
                                claim_attachment_id,
                                comments_warning,
                            }) => (
                                *issue,
                                moved,
                                // Whether its status is as it was once it
                                // is given back.
                                !moved || previous_state_id.is_some(),
                                previous_state_id,
                                claim_attachment_id,
                                comments_warning,
                            ),
                            Ok(
                                ClaimOutcome::NoLongerAvailable { .. }
                                | ClaimOutcome::ClaimedByAnother { .. }
                                | ClaimOutcome::NotFound,
                            ) => {
                                drop_pending_claim(&paths, &claim_id);
                                continue;
                            }
                            Ok(ClaimOutcome::Stopped) => {
                                drop_pending_claim(&paths, &claim_id);
                                break;
                            }
                            Err(err @ LinearError::MissingWorkflowState { .. }) => {
                                drop_pending_claim(&paths, &claim_id);
                                // Only this team lacks the configured status; record
                                // it and continue checking tickets from other teams.
                                // Nothing was changed: the ticket is still available.
                                bad_teams.insert(team_upper);
                                let why = err.to_string();
                                failed_issues.push(FailedTicket::new(id_upper, why, true));
                                continue;
                            }
                            Err(err) => {
                                drop_pending_claim(&paths, &claim_id);
                                // Do NOT create the worktree if transitioning to
                                // In Progress failed; otherwise the ticket would
                                // stay Available and be picked up again. The
                                // next claim would most likely fail too, so the
                                // check ends, and this ticket is not skipped.
                                fatal_error = Some(format!(
                                    "{}: {}",
                                    one_line(&id_upper),
                                    one_line_error(&err)
                                ));
                                break;
                            }
                        };

                        // Its labels can have changed since the tickets were
                        // listed. Leave it for whoever may take it now.
                        let labels = issue.summary.labels.nodes.iter().map(|l| l.name.as_str());
                        let systems = HostOs::asked_for(labels);
                        if !place.suits(&systems) {
                            let rb_errs = rollback_linear_claim(
                                &client,
                                &issue.summary.id,
                                previous_state_id.as_deref(),
                                claim_attachment_id.as_deref(),
                            );
                            drop_pending_claim(&paths, &claim_id);
                            if !rb_errs.is_empty() {
                                let systems = HostOs::names(&systems);
                                let why = format!("It was labelled for {systems} meanwhile");
                                failed_issues.push(FailedTicket::given_back(
                                    id_upper, tracker, why, restorable, rb_errs,
                                ));
                            }
                            continue;
                        }

                        pending_claim.confirmed = true;
                        pending_claim.moved = moved;
                        pending_claim.issue_id = issue.summary.id.clone();
                        pending_claim.issue_label = issue.summary.identifier.clone();
                        pending_claim.issue_url = issue.summary.url.clone();
                        pending_claim.previous_state_id = previous_state_id.clone();
                        pending_claim.claim_attachment_id = claim_attachment_id.clone();
                        pending_claim.ticket_settled = !moved && claim_attachment_id.is_none();
                        if let Err(error) = record_pending_claim(&paths, &pending_claim) {
                            cannot_record = true;
                            let rb_errs = rollback_linear_claim(
                                &client,
                                &issue.summary.id,
                                previous_state_id.as_deref(),
                                claim_attachment_id.as_deref(),
                            );
                            drop_pending_claim(&paths, &claim_id);
                            let folder = paths.root().display();
                            let why = format!(
                                "Could not start agent: Tempest could not save the claim in \
                                 {folder}: {error}"
                            );
                            failed_issues.push(FailedTicket::given_back(
                                id_upper, tracker, why, restorable, rb_errs,
                            ));
                            continue;
                        }

                        let detail = tempest_linear::provider::detail(tracker, &issue);
                        let images = client.download_images(&detail);
                        // Re-check repository capacity under the manager lock right
                        // before creation (in case a manual/CLI/MCP worktree was
                        // created during the claim & verify delay), and pick
                        // a non-colliding worktree/branch name if a previous archive
                        // kept the issue's Git branch.
                        enum CreateAttempt {
                            Created(TicketWorktree),
                            AlreadyLinked,
                            CopyLinked,
                            CapacityFull,
                            CannotRecord(String),
                            Failed(String),
                        }
                        // To be asked with the manager's lock held.
                        let in_the_way = |live_wts: &[Worktree]| {
                            let live_links_now = load_live_disk_links();
                            let own = own_paths(live_wts);
                            if live_links_now.values().any(|own| *own == ticket) {
                                return Some(CreateAttempt::AlreadyLinked);
                            }
                            if taken_ids(&live_links_now, &own).contains(&id_upper) {
                                return Some(CreateAttempt::CopyLinked);
                            }
                            (taken_places(&live_links_now, &own) >= max_concurrent)
                                .then_some(CreateAttempt::CapacityFull)
                        };
                        let make_here =
                            |reservation: tempest_control::placement::ReservationGuard,
                             pending_claim: &mut PendingLinearClaim| {
                                let result = {
                                    let mut mgr = manager.lock();
                                    let live_wts = mgr.current_worktrees(&repo.id);
                                    if let Some(attempt) = in_the_way(&live_wts) {
                                        return attempt;
                                    }
                                    let existing_wt_names: HashSet<String> = live_wts
                                        .iter()
                                        .map(|wt| wt.name.to_ascii_lowercase())
                                        .collect();
                                    let existing_local_branches: HashSet<String> = mgr
                                        .local_branches(&repo.id)
                                        .into_iter()
                                        .map(|name| name.to_ascii_lowercase())
                                        .collect();
                                    let (wt_name, branch_name) = unique_issue_names(
                                        &detail,
                                        &existing_wt_names,
                                        &existing_local_branches,
                                    );
                                    if let Some(planned) =
                                        mgr.planned_worktree_path(&repo.id, &wt_name)
                                    {
                                        pending_claim.worktree = Some(PendingWorktree {
                                            path: planned,
                                            branch: branch_name.clone(),
                                            branch_at: None,
                                            host_repo: None,
                                            machine_target: None,
                                            machine_id: None,
                                            made_from: MadeFrom::default(),
                                        });
                                        if let Err(error) =
                                            record_pending_claim(&paths, pending_claim)
                                        {
                                            pending_claim.worktree = None;
                                            let folder = paths.root().display();
                                            return CreateAttempt::CannotRecord(format!(
                                                "Tempest could not save the claim in {folder}: \
                                                 {error}"
                                            ));
                                        }
                                    }
                                    mgr.create_worktree_from_issue_with_options(
                                        &repo.id,
                                        Some(&wt_name),
                                        Some(&branch_name),
                                        &detail,
                                        CreateWorktreeOptions { prepare: PreparePolicy::Defer },
                                    )
                                };
                                match result {
                                    Ok(created) => {
                                        reservation.attach(&created.worktree.path);
                                        CreateAttempt::Created(TicketWorktree::Here(Box::new(
                                            created,
                                        )))
                                    }
                                    Err(err) => CreateAttempt::Failed(err.0),
                                }
                            };
                        // On a host without the manager's lock: a clone there
                        // can take minutes, and the window needs the manager.
                        // Nothing holds the repository's place meanwhile, so
                        // it is looked at again once the worktree is there.
                        let mut left_there = None;
                        let attempt = match place {
                            TicketTarget::Here(reservation) => {
                                make_here(reservation, &mut pending_claim)
                            }
                            TicketTarget::Host(place) => {
                                let precheck = {
                                    let mgr = manager.lock();
                                    in_the_way(&mgr.current_worktrees(&repo.id))
                                };
                                match precheck {
                                    Some(attempt) => attempt,
                                    None => {
                                        let mut recorder = ClaimRecorder {
                                            paths: &paths,
                                            claim: &mut pending_claim,
                                        };
                                        match ticket_hosts.make_recording(
                                            place,
                                            &systems,
                                            &detail,
                                            in_the_way,
                                            &mut recorder,
                                        ) {
                                            Ok(made) => CreateAttempt::Created(
                                                TicketWorktree::OnHost(Box::new(made)),
                                            ),
                                            Err(NotMade::InTheWay { what, left }) => {
                                                left_there = left;
                                                what
                                            }
                                            Err(NotMade::CannotRecord(error)) => {
                                                CreateAttempt::CannotRecord(error)
                                            }
                                            Err(NotMade::BeforeStart(_))
                                                if runs_here(&systems) =>
                                            {
                                                make_here(
                                                    ticket_hosts.reserve_here(),
                                                    &mut pending_claim,
                                                )
                                            }
                                            Err(
                                                NotMade::BeforeStart(error)
                                                | NotMade::Failed(error),
                                            ) => CreateAttempt::Failed(error),
                                        }
                                    }
                                }
                            }
                        };
                        let mut created = match attempt {
                            CreateAttempt::Created(created) => created,
                            CreateAttempt::AlreadyLinked => {
                                drop_pending_claim(&paths, &claim_id);
                                failed_issues.extend(
                                    left_there.map(|left| {
                                        FailedTicket::new(id_upper.clone(), left, false)
                                    }),
                                );
                                known_ids.insert(id_upper);
                                continue;
                            }
                            // Nothing works on this one, so give it back.
                            CreateAttempt::CopyLinked => {
                                let rb_errs = rollback_linear_claim(
                                    &client,
                                    &issue.summary.id,
                                    previous_state_id.as_deref(),
                                    claim_attachment_id.as_deref(),
                                );
                                drop_pending_claim(&paths, &claim_id);
                                let what = format!(
                                    "This repository began work on another {} before worktree creation",
                                    one_line(&id_upper)
                                );
                                failed_issues.extend(failed_in_giving_way(
                                    id_upper.clone(),
                                    tracker,
                                    what,
                                    left_there,
                                    restorable,
                                    rb_errs,
                                ));
                                known_ids.insert(id_upper);
                                continue;
                            }
                            CreateAttempt::CapacityFull => {
                                let rb_errs = rollback_linear_claim(
                                    &client,
                                    &issue.summary.id,
                                    previous_state_id.as_deref(),
                                    claim_attachment_id.as_deref(),
                                );
                                drop_pending_claim(&paths, &claim_id);
                                let what = "Repository reached its concurrent ticket limit before worktree creation";
                                failed_issues.extend(failed_in_giving_way(
                                    id_upper,
                                    tracker,
                                    what.to_owned(),
                                    left_there,
                                    restorable,
                                    rb_errs,
                                ));
                                break;
                            }
                            CreateAttempt::CannotRecord(err_msg) => {
                                cannot_record = true;
                                let rb_errs = rollback_linear_claim(
                                    &client,
                                    &issue.summary.id,
                                    previous_state_id.as_deref(),
                                    claim_attachment_id.as_deref(),
                                );
                                drop_pending_claim(&paths, &claim_id);
                                let why = format!("Could not start agent: {err_msg}");
                                failed_issues.push(FailedTicket::given_back(
                                    id_upper, tracker, why, restorable, rb_errs,
                                ));
                                continue;
                            }
                            CreateAttempt::Failed(err_msg) => {
                                let rb_errs = rollback_linear_claim(
                                    &client,
                                    &issue.summary.id,
                                    previous_state_id.as_deref(),
                                    claim_attachment_id.as_deref(),
                                );
                                drop_pending_claim(&paths, &claim_id);
                                failed_issues.push(FailedTicket::given_back(
                                    id_upper, tracker, err_msg, restorable, rb_errs,
                                ));
                                continue;
                            }
                        };

                        let worktree_path = created.path().to_owned();
                        let jj_bookmark = (repo.vcs_type == VcsType::Jj
                            && !is_on_host(&worktree_path))
                        .then(|| pending_claim.worktree.as_ref().map(|wt| wt.branch.clone()))
                        .flatten();
                        // Record the pending launch on disk before anything else
                        // so a crash or restart before launch finishes resumes
                        // the agent on the next startup.
                        let mut pending = PendingLinearLaunch {
                            tracker,
                            repo_id: repo.id.clone(),
                            repo_path: repo.path.clone(),
                            worktree_path: worktree_path.clone(),
                            // As the tracker has it: failures are kept by it.
                            issue_label: issue.summary.identifier.clone(),
                            issue_title: detail.title.clone(),
                            agent_kind,
                            prompt: String::new(),
                            unprepared: true,
                            prepare_warning: None,
                            jj_bookmark,
                            comments: 0,
                            images_of: None,
                            images_warning: None,
                            made_from: created.made_from(),
                            state: LaunchState::Unstarted,
                            answers_cleaned: true,
            extra: Default::default(),
                        };
                        let mut control = host.as_ref().map(|session_host| {
                            let caller = Caller {
                                agent_id: None,
                                worktree_path: Some(worktree_path.clone()),
                                cwd: worktree_path.clone(),
                                hc_terminal: None,
                                host: None,
                            };
                            let mut control = Control::new(
                                session_host.client().clone(),
                                paths.clone(),
                                caller,
                            );
                            control.hook_binary = hook_binary.clone();
                            control.mcp_binary = mcp_binary.clone();
                            control.mcp_hint = mcp_binary.is_some();
                            control.host_env = host_env(&worktree_path);
                            control
                        });
                        let settings = &prompt_settings[tracker];
                        pending.prompt_without_images(&detail, &images, settings);
                        let unrecorded = pending.record_new(&paths).err().map(|error| {
                            let folder = paths.root().display();
                            format!("Tempest could not save the launch in {folder}: {error}")
                        });
                        cannot_record = unrecorded.is_some();
                        // If Tempest ended now, nothing would start its agent.
                        // So the ticket is given back.
                        if let Some(why) = &unrecorded
                            && let DiscardOutcome::Removed { kept_branch } =
                                created.discard(&paths, &manager, &ticket_hosts, control.as_ref())
                        {
                            let rb_errs = rollback_linear_claim(
                                &client,
                                &issue.summary.id,
                                previous_state_id.as_deref(),
                                claim_attachment_id.as_deref(),
                            );
                            drop_pending_claim(&paths, &claim_id);
                            let why = format!("Could not start agent: {why}");
                            let mut failed = FailedTicket::given_back(
                                id_upper, tracker, why, restorable, rb_errs,
                            );
                            if let Some(left) = kept_branch {
                                let left = redact_kept_branch_notice(
                                    &trackers,
                                    tracker,
                                    &worktree_path,
                                    created.branch_name(),
                                    &left,
                                );
                                failed.with_kept_branch(left);
                            }
                            failed_issues.push(failed);
                            continue;
                        }
                        // The launch is now on record (or its worktree could not
                        // be taken back and its agent is about to start).
                        drop_pending_claim(&paths, &claim_id);
                        // One on a host whose launch could not be saved (and
                        // whose worktree could not be taken back) is not
                        // prepared: a script can take minutes while nothing is
                        // on record, so the agent is started at once instead.
                        let mut skipped_prepare = false;
                        let mut skipped_prepare_warning = None;
                        let prepared = match &mut created {
                            TicketWorktree::OnHost(made) => match &unrecorded {
                                None => {
                                    let run = || ticket_hosts.prepare(&made.path, false);
                                    let prepared = pending.prepare(&paths, &trackers, run);
                                    made.notes.extend(
                                        ticket_hosts
                                            .list_again(&made.path, &mut made.kept)
                                            .map(|warning| pending.shown_error(&trackers, &warning)),
                                    );
                                    prepared
                                }
                                Some(why) => {
                                    if ticket_hosts.has_prepare_script() {
                                        skipped_prepare = true;
                                        skipped_prepare_warning = Some(format!(
                                            "The prepare script was not run for {} issue {}: {}",
                                            tracker.name(),
                                            one_line(&detail.label()),
                                            one_line(why),
                                        ));
                                    }
                                    Ok(())
                                }
                            },
                            TicketWorktree::Here(made) => {
                                let jj_bookmark = pending.jj_bookmark.clone();
                                let run = || {
                                    prepare_here(
                                        &paths,
                                        &manager,
                                        &repo.path,
                                        &made.worktree.path,
                                        jj_bookmark.as_deref(),
                                        false,
                                    )
                                };
                                pending.prepare(&paths, &trackers, run)
                            }
                        };
                        if prepared.is_ok() {
                            pending.save_images(
                                &paths,
                                &trackers,
                                &detail,
                                images,
                                settings,
                                |images| match &unrecorded {
                                    None => Ok(save_images(&worktree_path, agent_kind, images)),
                                    // Its worktree could not be taken back. The
                                    // agent is started at once, without them.
                                    Some(why) => Err(images.unsaved(why)),
                                },
                            );
                        }
                        let prepared_ok = prepared.is_ok();
                        let base_prompt = pending.shown_prompt(&trackers, true);
                        let launch_prompt = if skipped_prepare {
                            format!(
                                "{base_prompt}\n\nThe repository's prepare script was not run in \
                                 this worktree, so dependencies or setup it handles may be \
                                 missing."
                            )
                        } else {
                            base_prompt
                        };
                        let (tab, first_prompt, launch_warning) = if let Some(control) =
                            &mut control
                        {
                            let prepared = prepared
                                .map_err(|why| ControlError::new(503, "host_unreachable", why));
                            let launched = prepared.and_then(|()| {
                                control.launch(LaunchAgentParams {
                                    agent: Some(agent_kind),
                                    prompt: Some(launch_prompt.clone()),
                                    worktree: Some(worktree_path.clone()),
                                    cwd_fallback: None,
                                    model: None,
                                    effort: None,
                                    plan_mode: false,
                                    label: None,
                                    focus: false,
                                    from_agent_id: None,
                                    no_header: true,
                                    ..Default::default()
                                })
                            });
                            match launched {
                                Ok(launched) => {
                                    pending.note_started(&paths);
                                    if let Some(res) = slot_reservation.as_mut() {
                                        res.consume_one();
                                    }
                                    let mut tab = default_worktree_tab(Some(
                                        agent_kind.to_pane_tab_kind(),
                                    ));
                                    tab.terminal_id = Some(launched.id);
                                    tab.reattach = true;
                                    (Some(tab), None, None)
                                }
                                Err(err) => {
                                    // Clean up the fresh worktree and roll back the
                                    // ticket's status so a transient herdr-core error
                                    // does not permanently occupy a pickup slot.
                                    let cleaned = created.discard(
                                        &paths,
                                        &manager,
                                        &ticket_hosts,
                                        Some(control),
                                    );
                                    if let DiscardOutcome::Removed { kept_branch } = cleaned {
                                        drop_launch(&paths, &worktree_path);
                                        let rb_errs = rollback_linear_claim(
                                            &client,
                                            &issue.summary.id,
                                            previous_state_id.as_deref(),
                                            claim_attachment_id.as_deref(),
                                        );
                                        let why =
                                            format!("Could not start agent: {}", err.message);
                                        let mut failed = FailedTicket::given_back(
                                            id_upper, tracker, why, restorable, rb_errs,
                                        );
                                        if let Some(left) = kept_branch {
                                            let left = redact_kept_branch_notice(
                                                &trackers,
                                                tracker,
                                                &worktree_path,
                                                created.branch_name(),
                                                &left,
                                            );
                                            failed.with_kept_branch(left);
                                        }
                                        failed_issues.push(failed);
                                        continue;
                                    }
                                    // Retry recording if the initial save
                                    // failed (e.g. a transient error); while
                                    // the launch is on record, a later check
                                    // will resume it in a terminal of its own,
                                    // so adding an unstarted tab here would
                                    // leave a second agent tab beside the
                                    // resumed one. Only when it still cannot be
                                    // recorded do we seed a tab with the
                                    // prompt, as no later check will resume it.
                                    let recorded =
                                        unrecorded.is_none() || pending.record_new(&paths).is_ok();
                                    let (tab, first_prompt) = if recorded {
                                        has_remaining_pending = true;
                                        (None, None)
                                    } else {
                                        (
                                            Some(default_worktree_tab(Some(
                                                agent_kind.to_pane_tab_kind(),
                                            ))),
                                            Some(launch_prompt),
                                        )
                                    };
                                    (
                                        tab,
                                        first_prompt,
                                        Some(format!(
                                            "Created worktree for {}, but could not start agent: {}",
                                            detail.label(),
                                            err.message
                                        )),
                                    )
                                }
                            }
                        } else {
                            // Test harness (`live == false`): seed the tab and
                            // prompt without spawning an external agent binary.
                            pending.note_started(&paths);
                            let tab = default_worktree_tab(Some(agent_kind.to_pane_tab_kind()));
                            (Some(tab), Some(launch_prompt), None)
                        };
                        let created_notice =
                            created.notice().map(|notice| pending.shown_error(&trackers, &notice));
                        let launch_warning = launch_warning
                            .map(|warning| pending.shown_error(&trackers, &warning));
                        let images_warning = pending
                            .images_warning
                            .as_deref()
                            .map(|warning| pending.shown_error(&trackers, warning));
                        let PendingLinearLaunch { prepare_warning, .. } = pending;
                        // Else it is why the agent could not be started.
                        let prepare_warning =
                            prepare_warning.filter(|_| prepared_ok).or(skipped_prepare_warning);

                        known_ids.insert(id_upper.clone());
                        if !move_to_in_progress {
                            locally_claimed.lock().insert(ticket);
                        }

                        let warnings: Vec<String> = [
                            comments_warning,
                            images_warning,
                            created_notice,
                            prepare_warning,
                            launch_warning,
                        ]
                        .into_iter()
                        .flatten()
                        .collect();
                        let warning = (!warnings.is_empty()).then(|| warnings.join("\n"));

                        picked.push(PickedUpTicket {
                            worktree_path,
                            linked_at: match &created {
                                TicketWorktree::Here(made) => made.linked_at,
                                TicketWorktree::OnHost(made) => made.linked_at,
                            },
                            pr_checkout_cleared_at: match &created {
                                TicketWorktree::Here(made) => made.pr_checkout_at,
                                TicketWorktree::OnHost(_) => None,
                            },
                            on_host: match created {
                                TicketWorktree::Here(_) => None,
                                TicketWorktree::OnHost(made) => Some(made.kept),
                            },
                            detail,
                            tab,
                            first_prompt,
                            warning,
                        });
                    }

                    let worktrees = (!picked.is_empty() || local_worktrees_changed)
                        .then(|| manager.lock().worktrees(&repo.id));
                    PollOutcome {
                        tracker,
                        repo_id: repo.id,
                        repo_path: repo.path,
                        repo_name: repo.name,
                        move_to_in_progress,
                        picked,
                        recovered,
                        started_on_hosts,
                        adopted_clones,
                        claim_notices,
                        has_remaining_pending,
                        settled,
                        worktrees,
                        failed_issues,
                        available: Some(available),
                        error: fatal_error,
                        waiting: cap_wait.or_else(|| system_wait.message()),
                    }
                })
                .await;
            // Launches were put on record, or given up.
            let on_record = cx
                .background_executor()
                .spawn(async move { LaunchesOnRecord::read(&records) })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.show_launches_on_record(on_record, cx);
                this.linear_auto.in_flight_repos.remove(&outcome.repo_path);
                this.linear_auto.in_flight_slots.remove(&outcome.repo_path);
                this.linear_auto.in_flight_cancel.remove(&outcome.repo_path);
                this.linear_auto.in_flight_recovered_worktrees.remove(&outcome.repo_path);
                this.linear_auto.recovered_on_startup.insert(outcome.repo_path.clone());
                if outcome.has_remaining_pending {
                    this.linear_auto.has_pending_launches.insert(outcome.repo_path.clone());
                } else {
                    this.linear_auto.has_pending_launches.remove(&outcome.repo_path);
                }
                let repo_exists = this.repos.iter().any(|r| r.path == outcome.repo_path);
                if !repo_exists {
                    this.linear_auto.status.remove(&outcome.repo_path);
                    this.linear_auto.due_now.remove(&outcome.repo_path);
                    if !this.linear_auto.due_now.is_empty() {
                        this.poll_linear_auto(cx);
                    }
                    cx.notify();
                    return;
                }

                if let Some(worktrees) = outcome.worktrees {
                    this.worktrees.insert(outcome.repo_id.clone(), worktrees);
                }

                let mut notices = outcome.claim_notices;
                let mut last_picked = None;
                let tracker = outcome.tracker;
                let repo_name = one_line(&outcome.repo_name);
                let mut settled = outcome.settled;
                for adopted in outcome.adopted_clones {
                    this.keep_adopted_clone(adopted, cx);
                }
                for (path, kept) in outcome.started_on_hosts {
                    this.keep_on_host(&path, &kept, cx);
                }
                for rec in outcome.recovered {
                    settled.push(rec.worktree_path.clone());
                    if let Some(kept) = &rec.on_host {
                        this.keep_on_host(&rec.worktree_path, kept, cx);
                    }
                    this.reconcile_linear_tab(rec.worktree_path, rec.tab, rec.first_prompt, cx);
                    notices.push(format!(
                        "Resumed agent for {} issue {} ({}) in {repo_name}.",
                        rec.tracker,
                        one_line(&rec.issue_label),
                        one_line(&rec.issue_title)
                    ));
                    notices.extend(rec.warnings.iter().map(one_line_error));
                }
                for item in outcome.picked {
                    let label = item.detail.label();
                    if !outcome.move_to_in_progress
                        && let Some(id) = &item.detail.identifier
                    {
                        this.linear_auto
                            .locally_claimed
                            .lock()
                            .insert(Ticket::new(tracker, id, &item.detail.url));
                    }
                    let mut whereabouts = repo_name.clone();
                    let mut replaced_on_host = false;
                    if let Some(kept) = &item.on_host {
                        replaced_on_host = this.keep_on_host(&item.worktree_path, kept, cx);
                        whereabouts.push_str(&format!(" on {}", one_line(&kept.repo.machine)));
                    }
                    if let Some(at) = item.linked_at {
                        let (path, issue) = (item.worktree_path.clone(), item.detail.to_linked());
                        this.issue_links.insert_as_of(path, issue, at);
                    } else if replaced_on_host {
                        this.forget_host_issues(std::slice::from_ref(&item.worktree_path), cx);
                    }
                    if let Some(at) = item.pr_checkout_cleared_at {
                        this.pr_checkouts.remove_as_of(&item.worktree_path, at);
                    }
                    if let Some(tab) = item.tab {
                        this.reconcile_linear_tab(item.worktree_path, tab, item.first_prompt, cx);
                    }
                    notices.push(format!(
                        "Picked up {tracker} issue {label} ({}) in {whereabouts}.",
                        one_line(&item.detail.title)
                    ));
                    if let Some(warn) = item.warning {
                        notices.push(warn);
                    }
                    last_picked = Some(label);
                }

                let active_count =
                    this.taken_ticket_places_in(&outcome.repo_id, &outcome.repo_path);
                let max_concurrent = this
                    .repo_settings
                    .get(&outcome.repo_path)
                    .and_then(|s| s.tracker_config(s.tracker()))
                    .map(LinearRepoConfig::effective_max_concurrent)
                    .unwrap_or(LinearRepoConfig::DEFAULT_MAX_CONCURRENT);
                let status = this.linear_auto.status.entry(outcome.repo_path.clone()).or_default();
                status.stop_skipping(|skipped| {
                    let worktree = skipped.ticket.worktree.as_ref();
                    worktree.is_some_and(|path| settled.contains(path))
                });
                if let Some(available) = &outcome.available {
                    status.note_available(available);
                }
                // Every ticket is named: a launch that is given up is not heard
                // of again.
                let failed: Vec<String> =
                    outcome.failed_issues.iter().map(|ticket| one_line(&ticket.shown_id)).collect();
                let overflow_kept_branches = overflow_kept_branch_notices(
                    tracker,
                    outcome.error.is_some(),
                    &outcome.failed_issues,
                );
                let any_new = status.note_errors(outcome.error, outcome.failed_issues);
                let failure = (!status.last_errors.is_empty()).then(|| {
                    let errors = errors_notice(&status.last_errors, &failed);
                    format!("{tracker} auto-pickup for {repo_name}: {errors}")
                });
                status.last_checked_ms = Some(now_ms());
                status.active_count = active_count;
                status.max_concurrent = max_concurrent;
                status.waiting = outcome.waiting;
                if let Some(label) = last_picked {
                    status.last_picked_up = Some(label);
                }

                // What is not new is only said again beside other news, which
                // takes the place of the notice that said it.
                if any_new || !notices.is_empty() || !overflow_kept_branches.is_empty() {
                    notices.extend(failure);
                    notices.extend(overflow_kept_branches);
                    this.show_notice(notices.join("\n"), cx);
                }

                if let Some(forget_errors) = this.linear_auto.due_now.remove(&outcome.repo_path) {
                    this.trigger_linear_pickup_for_repo(&outcome.repo_path, forget_errors, cx);
                }
                // Wake any other repositories that deferred because this poll
                // held the remaining global agent slot(s).
                if !this.linear_auto.due_now.is_empty() {
                    this.poll_linear_auto(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Place an automatically picked-up ticket's agent tab into its worktree's
    /// pane tree without overwriting an already-adopted terminal, existing
    /// tabs, splits, or a terminal moved to a detached window.
    fn reconcile_linear_tab(
        &mut self,
        wt_path: String,
        tab: PaneTab,
        first_prompt: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let (Some(prompt), Some(tid)) = (first_prompt, tab.terminal_id.clone()) {
            self.first_prompts.insert((wt_path.clone(), tid), prompt);
        }
        if let Some(wanted) = tab.terminal_id.as_deref()
            && self.locate_terminal_in_any(&wt_path, wanted).is_some()
        {
            return;
        }
        // So that its agent ends when it is closed or its worktree deleted,
        // even if that is the next thing that happens.
        if let Some(tid) = tab.terminal_id.clone() {
            self.tab_terminals.insert((wt_path.clone(), tid));
        }
        if let Some(existing_tree) = self.trees.get(&wt_path) {
            let target_pane_id = self
                .primary_window_for(&wt_path)
                .and_then(|w| w.focused_pane.as_deref())
                .filter(|id| existing_tree.find_pane(id).is_some())
                .map(str::to_owned)
                .or_else(|| existing_tree.all_panes().first().map(|p| p.id.clone()));
            if let Some(pane_id) = target_pane_id {
                let updated = existing_tree.updating_pane(&pane_id, &|pane| {
                    let mut pane = pane.clone();
                    if pane.selected_tab_id.is_none() {
                        pane.selected_tab_id = Some(tab.id.clone());
                    }
                    pane.tabs.push(tab.clone());
                    pane
                });
                self.trees.insert(wt_path.clone(), updated);
                self.save_tree(&wt_path, cx);
                return;
            }
        }
        self.trees.insert(wt_path.clone(), PaneNode::Leaf(Pane::new(Some(tab))));
        self.save_tree(&wt_path, cx);
    }
}

fn agent_kind_for_pane(kind: PaneTabKind) -> Option<AgentKind> {
    match kind {
        PaneTabKind::Claude => Some(AgentKind::Claude),
        PaneTabKind::Codex => Some(AgentKind::Codex),
        PaneTabKind::Pi => Some(AgentKind::Pi),
        PaneTabKind::Antigravity => Some(AgentKind::Antigravity),
        PaneTabKind::Vibe => Some(AgentKind::Vibe),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use gpui_kit::TestAppContext;
    use serde_json::json;
    use tempest_core::config::{IssueTracker, LinearRepoConfig};
    use tempest_core::host_os::HostOs;
    use tempest_core::issue::IssueLinkStore;
    use tempest_core::placement::PlacementConfig;
    use tempest_core::types::{AgentKind, VcsType};
    use tempest_core::worktree::SourceRepo;
    use tempest_linear::credentials::{MemoryStore, Saved};
    use tempest_linear::fake::{FakeLinear, comment_json, issue_json};
    use tempest_linear::{Auth, Credentials, LinearClient, LinearIssueProvider};

    use super::LinearAutoToggleState;
    use crate::app_view::AppView;
    use crate::app_view::dialogs::{Dialog, DialogState};
    use crate::app_view::test_support::{
        app_on_jj_repo, app_on_repo, app_on_repo_in_root, eventually, git, linux_host,
    };
    use crate::app_view::worktree_links::IssueLinksOnDisk;
    use tempest_core::hosts::HostRepo;

    use crate::app_view::ticket_hosts::{
        HostTicketWorktree, MadeClone, MadeFrom, NotMade, TicketHosts, TicketPlace,
    };

    fn connect_fake_linear(
        fake: &FakeLinear,
        view: &gpui_kit::Entity<crate::app_view::AppView>,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        fake.accept_api_key("lin_api_auto");
        let store = MemoryStore::with(Saved {
            credentials: Credentials::ApiKey { key: "lin_api_auto".into() },
            account: None,
        });
        let auth = Auth::new(Arc::new(store), fake.endpoints.clone());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.trackers.linear = LinearIssueProvider::new(LinearClient::new(auth));
            });
        });
    }

    #[test]
    fn a_trackers_error_stays_on_the_line_of_the_ticket_not_given_back() {
        let fake = FakeLinear::start();
        fake.accept_api_key("lin_api_auto");
        fake.add_issue(issue_json("TEM-9", "Task", "Fix it", "me/tem-9"));
        fake.set_update_error(Some("Update denied\nPicked up TEM-10"));
        let store = MemoryStore::with(Saved {
            credentials: Credentials::ApiKey { key: "lin_api_auto".into() },
            account: None,
        });
        let client = LinearClient::new(Auth::new(Arc::new(store), fake.endpoints.clone()));
        let errors = super::rollback_linear_claim(&client, "id-TEM-9", Some("todo"), None);
        assert_eq!(
            super::append_rollback_errors(IssueTracker::Linear, "It failed".into(), errors),
            "It failed (rollback incomplete: could not restore previous Linear status: Linear: \
             Update denied · Picked up TEM-10; ticket may still be In Progress in Linear)"
        );
    }

    fn hosted_agent(state: Option<&str>) -> crate::app_view::agents::Hosted {
        crate::app_view::agents::Hosted {
            address: "t1".into(),
            worktree: "/nowhere".into(),
            kind: "claude".into(),
            pid: None,
            state: state.map(str::to_owned),
            labelled_at: 0,
            turn: 1,
            seen_turn: 1,
            session: None,
            instance: None,
            created_ms: 0,
            notify_on_complete: true,
        }
    }

    #[test]
    fn a_launch_left_by_an_older_version_is_from_linear() {
        let made_from = MadeFrom {
            remote: Some("a1b2".into()),
            commit: Some("c3d4".into()),
            new_clone: Some("/home/me/app".into()),
        };
        let launch = |tracker| super::PendingLinearLaunch {
            tracker,
            repo_id: "r".into(),
            repo_path: "/r".into(),
            worktree_path: "/w".into(),
            issue_label: "TEM-9".into(),
            issue_title: "Task".into(),
            agent_kind: tempest_core::types::AgentKind::Claude,
            prompt: "Do it".into(),
            unprepared: true,
            prepare_warning: Some("It failed".into()),
            jj_bookmark: None,
            comments: 3,
            images_of: Some(ticket("TEM-9", "me/task").to_linked()),
            images_warning: Some("One is missing".into()),
            made_from: made_from.clone(),
            state: super::LaunchState::Marked(uuid::Uuid::from_u128(7)),
            answers_cleaned: true,
            extra: Default::default(),
        };
        let read = |value: &serde_json::Value| {
            let launch = super::PendingLinearLaunch::from_json(value).unwrap();
            let images_of = launch.images_of.map(|issue| issue.label());
            let images = (launch.comments, images_of, launch.images_warning);
            let prepare = (launch.unprepared, launch.prepare_warning);
            (launch.tracker, launch.made_from, launch.state, images, prepare)
        };
        let mut kept = launch(IssueTracker::Ptrack).to_json();
        let images = (3, Some("TEM-9".to_owned()), Some("One is missing".to_owned()));
        let marked = super::LaunchState::Marked(uuid::Uuid::from_u128(7));
        let prepare = (true, Some("It failed".to_owned()));
        assert_eq!(read(&kept), (IssueTracker::Ptrack, made_from, marked, images, prepare));
        for later in [
            "tracker",
            "hostRemote",
            "hostCommit",
            "hostNewClone",
            "unstarted",
            "started",
            "comments",
            "imagesOf",
            "imagesWarning",
            "unprepared",
            "prepareWarning",
        ] {
            kept.as_object_mut().unwrap().remove(later).expect(later);
        }
        let (no_images, prepared) = ((0, None, None), (false, None));
        assert_eq!(
            read(&kept),
            (
                IssueTracker::Linear,
                MadeFrom::default(),
                super::LaunchState::Unstarted,
                no_images,
                prepared,
            )
        );
        // Anything but a plain no is not taken for prepared.
        for (said, is) in [(json!(false), false), (json!("true"), true), (json!(null), true)] {
            kept["unprepared"] = said;
            assert_eq!(read(&kept).4.0, is);
        }
        // It names a file, and nothing outside its folder.
        kept["unstarted"] = json!("../../hosts.json");
        assert_eq!(read(&kept).2, super::LaunchState::Unstarted);
        // Only a plain true marks a launch as already started, and a valid
        // `unstarted` mark always takes precedence over `started`.
        for (said, is) in [
            (json!(true), super::LaunchState::Started),
            (json!(false), super::LaunchState::Unstarted),
            (json!("true"), super::LaunchState::Unstarted),
            (json!(null), super::LaunchState::Unstarted),
        ] {
            kept["started"] = said;
            assert_eq!(read(&kept).2, is);
        }
        kept["started"] = json!(true);
        kept["unstarted"] = json!(uuid::Uuid::from_u128(7).to_string());
        assert_eq!(read(&kept).2, marked);
    }

    #[test]
    fn a_launch_is_on_record_before_its_images_are_saved() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::Paths::new(dir.path().join("config"));
        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let path = worktree.display().to_string();
        let on_record = || super::load_pending_launches(&paths).remove(&path).expect("a record");
        let mut launch = super::PendingLinearLaunch {
            tracker: IssueTracker::Linear,
            repo_id: "r".into(),
            repo_path: "/r".into(),
            worktree_path: path.clone(),
            issue_label: "TEM-9".into(),
            issue_title: "Task".into(),
            agent_kind: AgentKind::Claude,
            prompt: String::new(),
            unprepared: false,
            prepare_warning: None,
            jj_bookmark: None,
            comments: 0,
            images_of: None,
            images_warning: None,
            made_from: Default::default(),
            state: super::LaunchState::Unstarted,
            answers_cleaned: true,
            extra: Default::default(),
        };
        let issue = ticket("TEM-9", "me/task");
        let settings =
            super::PromptSettings { here: Some("Be brief".into()), ..Default::default() };
        let image = |name: &str, url: &str| {
            let (name, url) = (name.to_owned(), url.to_owned());
            (url.clone(), tempest_core::issue::images::IssueImage { name, url })
        };
        let images = || {
            super::DownloadedImages::fetch(
                std::time::Instant::now(),
                [image("shot", "/files/1"), image("lost", "/files/2")],
                |address| if address == "/files/1" { Ok(PNG.to_vec()) } else { Err("gone".into()) },
            )
        };
        let trackers = super::PerTracker {
            linear: LinearIssueProvider::new(LinearClient::new(Auth::new(
                Arc::new(MemoryStore::with(Saved {
                    credentials: Credentials::ApiKey { key: "lin_api_test_key_12345".into() },
                    account: None,
                })),
                tempest_linear::Endpoints::default(),
            ))),
            ptrack: LinearIssueProvider::new(LinearClient::new(Auth::ptrack(Arc::new(
                MemoryStore::default(),
            )))),
        };
        // Its host could not be asked. An agent started now is told, and one
        // that has to wait gets them after all.
        launch.prompt_without_images(&issue, &images(), &settings);
        launch.record_new(&paths).unwrap();
        launch.save_images(&paths, &trackers, &issue, images(), &settings, |images| {
            Err(images.unsaved("the host is away"))
        });
        assert!(launch.prompt.contains("/files/1: the host is away"), "{}", launch.prompt);
        assert!(
            launch.images_warning.as_ref().is_some_and(|told| told.contains("the host is away"))
        );
        let waits = on_record();
        assert_eq!(waits.images_of, Some(issue.to_linked()));
        assert_eq!(
            (waits.prompt, waits.images_warning),
            (launch.prompt.clone(), launch.images_warning.clone())
        );

        // What the next run finds if this one ends while saving them.
        launch.prompt_without_images(&issue, &images(), &settings);
        launch.record_new(&paths).unwrap();
        launch.save_images(&paths, &trackers, &issue, images(), &settings, |images| {
            let left = on_record();
            assert_eq!(left.images_of, Some(issue.to_linked()));
            let why = "- shot, shown as /files/1: Tempest ended before it was saved";
            assert!(left.prompt.contains(why), "{}", left.prompt);
            assert!(left.prompt.ends_with("Be brief"), "{}", left.prompt);
            Ok(images.save(&worktree, None))
        });
        // And if it ends before the agent is started.
        let done = on_record();
        assert_eq!((&done.images_of, &done.prompt), (&None, &launch.prompt));
        assert_eq!(
            done.images_warning.as_deref(),
            Some("The agent did not get 1 image of Linear issue TEM-9: gone")
        );
        let saved = format!("- @{path}/.tempest/issue-images/image-1.png (shot");
        assert!(done.prompt.contains(&saved), "{}", done.prompt);
        assert!(!done.prompt.contains("Tempest ended"), "{}", done.prompt);

        // Without images there is nothing left to get.
        let none = super::DownloadedImages::default();
        launch.prompt_without_images(&issue, &none, &settings);
        launch.record_new(&paths).unwrap();
        launch
            .save_images(&paths, &trackers, &issue, none, &settings, |_| panic!("nothing to save"));
        assert_eq!((on_record().images_of, on_record().images_warning), (None, None));
        assert!(!on_record().prompt.contains("images"), "{}", on_record().prompt);

        // One on a host has a mark as well, and without either it is not on
        // record. Nothing is left of the other then.
        let marks = paths.root().join(super::UNSTARTED_DIR);
        let file = super::pending_launches_path(&paths);
        launch.worktree_path = "ssh://box/w".into();
        std::fs::write(&marks, "").unwrap();
        launch.record_new(&paths).unwrap_err();
        assert!(!super::load_pending_launches(&paths).contains_key(&launch.worktree_path));
        std::fs::remove_file(&marks).unwrap();
        std::fs::remove_file(&file).unwrap();
        block_launches(&paths);
        launch.record_new(&paths).unwrap_err();
        assert_eq!(launch.state, super::LaunchState::Unstarted);
        assert_eq!(std::fs::read_dir(&marks).unwrap().count(), 0);
        std::fs::remove_dir_all(&file).unwrap();
        launch.record_new(&paths).unwrap();
        assert_eq!(std::fs::read_dir(&marks).unwrap().count(), 1);
        assert_eq!(launch.is_started(&paths), Some(false));
    }

    /// Let no launch be put on record, as when the disk is full.
    fn block_launches(paths: &super::Paths) {
        std::fs::create_dir_all(super::pending_launches_path(paths).join("in the way")).unwrap();
    }

    #[gpui_kit::test]
    fn a_ticket_is_given_back_when_its_launch_cannot_be_saved(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (fake, repo) = connect(&view, cx);
        fake.add_file("/files/a/b", PNG);
        let text = format!("Like ![this]({}/a/b)", fake.endpoints.files);
        add_issue(&fake, "TEM-1", &text, &[]);
        add_issue(&fake, "TEM-2", "Fix it", &[]);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let made = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let manager = app.core.read(cx).manager.clone().unwrap();
                let made = manager.lock().worktrees(&repo.id);
                made.into_iter()
                    .map(|wt| wt.path)
                    .filter(|path| *path != repo.path)
                    .collect::<Vec<_>>()
            })
        };
        let nothing: Vec<String> = Vec::new();

        // 1. No worktree is left of it, and the next ticket is not even
        //    claimed: its launch could not be saved either.
        block_launches(&paths);
        let (error, _) = poll_for_error(&view, &repo, 2, cx);
        let error = error.expect("the user is told");
        let why = format!(
            "TEM-1: Could not start agent: Tempest could not save the launch in {}: ",
            paths.root().display()
        );
        assert!(error.starts_with(&why) && !error.contains("TEM-2"), "{error}");
        assert_eq!(made(cx), nothing);
        for id in ["TEM-1", "TEM-2"] {
            assert_eq!((state(&fake, id).as_str(), fake.attachment_claim_id(id)), ("Todo", None));
        }
        assert!(IssueLinkStore::load(&paths).all().is_empty());

        // 2. One whose worktree cannot be taken back gets its agent at once,
        //    without its images. The next ticket is left alone here too.
        let archive = |script: &str, cx: &mut gpui_kit::VisualTestContext| {
            let settings = tempest_core::config::RepoSettings {
                archive_script: script.to_owned(),
                ..Default::default()
            };
            view.update(cx, |app, cx| {
                let manager = app.core.read(cx).manager.clone().unwrap();
                manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
            });
        };
        archive("exit 1", cx);
        assert_eq!(poll(&view, &repo, 2, cx), None);
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        assert_eq!(
            (state(&fake, "TEM-2").as_str(), fake.attachment_claim_id("TEM-2")),
            ("Todo", None)
        );
        let [path] = &made(cx)[..] else { panic!("one worktree: {:?}", made(cx)) };
        assert!(!Path::new(path).join(".tempest/issue-images").exists());
        let missing = format!("Tempest could not save the launch in {}: ", paths.root().display());
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let prompts: Vec<_> =
                core.first_prompts.iter().filter(|((at, _), _)| at == path).collect();
            let [(_, prompt)] = prompts[..] else { panic!("one agent: {prompts:?}") };
            assert!(prompt.contains("- this, shown as "), "{prompt}");
            assert!(prompt.contains(&missing), "{prompt}");
            let told = core.notice.as_deref().unwrap_or_default();
            let image = "The agent did not get 1 image of Linear issue TEM-1: ";
            assert!(told.contains(&format!("{image}{missing}")), "{told}");
        });

        // 3. Once launches can be saved again, so can the next ticket's.
        archive("", cx);
        std::fs::remove_dir_all(super::pending_launches_path(&paths)).unwrap();
        assert_eq!(poll(&view, &repo, 2, cx), None);
        assert_eq!(state(&fake, "TEM-2"), "In Progress");
        assert_eq!(made(cx).len(), 2);
    }

    #[test]
    fn an_unreadable_or_corrupt_pending_launches_file_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::Paths::new(dir.path());
        let file = super::pending_launches_path(&paths);
        let marks_dir = dir.path().join(super::UNSTARTED_DIR);
        let marks = || std::fs::read_dir(&marks_dir).unwrap().count();
        let make_launch = |path: &str, label: &str| super::PendingLinearLaunch {
            tracker: IssueTracker::Linear,
            repo_id: "r".into(),
            repo_path: "/r".into(),
            worktree_path: path.into(),
            issue_label: label.into(),
            issue_title: "Task".into(),
            agent_kind: AgentKind::Claude,
            prompt: "Do it".into(),
            unprepared: false,
            prepare_warning: None,
            jj_bookmark: None,
            comments: 0,
            images_of: None,
            images_warning: None,
            made_from: Default::default(),
            state: super::LaunchState::Unstarted,
            answers_cleaned: true,
            extra: Default::default(),
        };

        let mut first = make_launch("ssh://box/1", "TEM-1");
        first.record_new(&paths).unwrap();
        let original = std::fs::read(&file).unwrap();
        assert_eq!(marks(), 1);

        // 1. Mode 000: recording another launch, updating, or dropping fails
        //    without replacing the file or removing the first launch's mark.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let set_mode = |mode| {
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            set_mode(0o000);
            let enforced = std::fs::read(&file).is_err();
            if enforced {
                let mut second = make_launch("ssh://box/2", "TEM-2");
                let err = second.record_new(&paths).unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
                assert_eq!(second.state, super::LaunchState::Unstarted);
                assert_eq!(marks(), 1);

                assert_eq!(
                    first.record(&paths).unwrap_err().kind(),
                    std::io::ErrorKind::PermissionDenied
                );
                super::drop_launch(&paths, &first.worktree_path);
                super::forget_started_launch(&paths, &first.worktree_path);
                assert_eq!(marks(), 1);
            }
            set_mode(0o600);
            assert_eq!(std::fs::read(&file).unwrap(), original);
            assert_eq!(super::load_pending_launches(&paths).len(), 1);
        }

        // 2. Invalid JSON, empty file, and non-object JSON all refuse writes
        //    and leave the existing bytes untouched.
        for bad in ["{not valid json", "", "[]", "null"] {
            std::fs::write(&file, bad).unwrap();
            let mut second = make_launch("ssh://box/2", "TEM-2");
            let err = second.record_new(&paths).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{bad:?}: {err}");
            assert_eq!(second.state, super::LaunchState::Unstarted);
            assert_eq!(marks(), 1);

            assert_eq!(first.record(&paths).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
            super::drop_launch(&paths, &first.worktree_path);
            super::forget_started_launch(&paths, &first.worktree_path);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), bad);
            assert_eq!(marks(), 1);
        }

        // 3. One entry not understood (e.g. a future agent kind) is preserved
        //    verbatim across writes while readable launches can still be read,
        //    added, updated, and removed cleanly (and cannot overwrite the
        //    unreadable entry on key collision).
        let mut with_unknown: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&original).unwrap();
        let mut unknown = first.to_json();
        unknown["worktreePath"] = json!("ssh://box/future");
        unknown["agentKind"] = json!("future_agent");
        with_unknown.insert("ssh://box/future".into(), unknown.clone());
        let with_unknown_text =
            serde_json::to_string_pretty(&serde_json::Value::Object(with_unknown)).unwrap();
        std::fs::write(&file, &with_unknown_text).unwrap();

        assert_eq!(
            super::load_pending_launches(&paths).keys().collect::<Vec<_>>(),
            ["ssh://box/1"]
        );
        assert_eq!(super::LaunchesOnRecord::read(&paths).worktrees(), ["ssh://box/1"]);

        // Key collision with an unreadable entry is refused.
        let mut colliding = make_launch("ssh://box/future", "TEM-X");
        let err = colliding.record_new(&paths).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(colliding.state, super::LaunchState::Unstarted);
        assert_eq!(marks(), 1);

        // Recording another launch keeps both readable and unreadable entries.
        let mut second = make_launch("ssh://box/2", "TEM-2");
        second.record_new(&paths).unwrap();
        assert_eq!(marks(), 2);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(raw["ssh://box/future"], unknown);
        assert!(raw.get("ssh://box/1").is_some());
        assert!(raw.get("ssh://box/2").is_some());

        // A started host launch can be forgotten cleanly, and dropping the
        // remaining readable launch cleans up its mark while keeping the file
        // with the unreadable entry intact.
        first.note_started(&paths);
        super::forget_started_launch(&paths, &first.worktree_path);
        assert_eq!(
            super::load_pending_launches(&paths).keys().collect::<Vec<_>>(),
            ["ssh://box/2"]
        );
        super::drop_launch(&paths, &second.worktree_path);
        assert_eq!(marks(), 0);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(raw, json!({ "ssh://box/future": unknown }));
    }

    #[test]
    fn duplicate_keys_unknown_fields_and_mismatched_keys_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::Paths::new(dir.path());
        let file = super::pending_launches_path(&paths);
        let make_launch = |path: &str, label: &str| super::PendingLinearLaunch {
            tracker: IssueTracker::Linear,
            repo_id: "r".into(),
            repo_path: "/r".into(),
            worktree_path: path.into(),
            issue_label: label.into(),
            issue_title: "Task".into(),
            agent_kind: AgentKind::Claude,
            prompt: "Do it".into(),
            unprepared: false,
            prepare_warning: None,
            jj_bookmark: None,
            comments: 0,
            images_of: None,
            images_warning: None,
            made_from: Default::default(),
            state: super::LaunchState::Unstarted,
            answers_cleaned: true,
            extra: Default::default(),
        };

        // 1. Duplicate JSON keys (including escaped forms) refuse writes so
        //    neither launch is silently discarded.
        let dup_first = make_launch("/w", "TEM-1").to_json().to_string();
        let dup_second = make_launch("/w", "TEM-2").to_json().to_string();
        let duplicate_json = format!("{{\"/w\":{dup_first},\"/\\u0077\":{dup_second}}}");
        std::fs::write(&file, &duplicate_json).unwrap();
        let mut other = make_launch("/other", "TEM-3");
        let err = other.record_new(&paths).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("has duplicate entries"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), duplicate_json);

        // 2. Unknown fields written by a newer version stay intact when other
        //    launches are recorded or the same launch is updated.
        let mut with_extra = make_launch("/w1", "TEM-1").to_json();
        with_extra["resumeSessionId"] = json!("session-17");
        std::fs::write(&file, json!({ "/w1": with_extra }).to_string()).unwrap();

        let mut second = make_launch("/w2", "TEM-2");
        second.record_new(&paths).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(raw["/w1"]["resumeSessionId"], json!("session-17"));
        assert_eq!(raw["/w2"]["issueLabel"], json!("TEM-2"));

        let mut updated_first = make_launch("/w1", "TEM-1");
        updated_first.prepare_warning = Some("warn".into());
        updated_first.record(&paths).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(raw["/w1"]["resumeSessionId"], json!("session-17"));
        assert_eq!(raw["/w1"]["prepareWarning"], json!("warn"));

        // 3. An entry whose outer key disagrees with its `worktreePath` cannot
        //    be overwritten by a new launch for that outer key, and stays
        //    intact across writes for unrelated worktrees.
        let mismatched = make_launch("/work/TEM-1", "TEM-1").to_json();
        std::fs::write(&file, json!({ "/work/TEM-2": mismatched }).to_string()).unwrap();

        let mut colliding = make_launch("/work/TEM-2", "TEM-2");
        let err = colliding.record_new(&paths).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(raw, json!({ "/work/TEM-2": mismatched }));

        let mut unrelated = make_launch("/work/TEM-3", "TEM-3");
        unrelated.record_new(&paths).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(raw["/work/TEM-2"], mismatched);
        assert_eq!(raw["/work/TEM-3"]["issueLabel"], json!("TEM-3"));
    }

    #[gpui_kit::test]
    fn waiting_launches_are_kept_when_their_file_cannot_be_read_during_pickup(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let (fake, repo) = connect(&view, cx);
        add_issue(&fake, "TEM-2", "Fix it", &[]);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let file = super::pending_launches_path(&paths);

        let waiting = json!({
            &scratch.worktree: {
                "tracker": "linear",
                "repoId": repo.id,
                "repoPath": repo.path,
                "worktreePath": scratch.worktree,
                "issueLabel": "TEM-1",
                "issueTitle": "Waiting task",
                "agentKind": "claude",
                "prompt": "RECOVERED_PROMPT_FOR_TEM_1",
                "answersCleaned": true,
            }
        });
        let waiting_text = waiting.to_string();
        std::fs::write(&file, &waiting_text).unwrap();

        // 1. Unreadable file (mode 000) in a writable folder: TEM-2 is given
        //    back, the user is told, and TEM-1 is still in the file.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let set_mode = |mode| {
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            };
            set_mode(0o000);
            let enforced = std::fs::read(&file).is_err();
            if enforced {
                let (error, _) = poll_for_error(&view, &repo, 2, cx);
                let error = error.expect("the user is told");
                assert!(error.contains("could not read linear-pending-launches.json"), "{error}");
                assert_eq!(
                    (state(&fake, "TEM-2").as_str(), fake.attachment_claim_id("TEM-2")),
                    ("Todo", None)
                );
                view.read_with(cx, |app, cx| {
                    assert!(
                        app.core.read(cx).linear_auto.has_pending_launches.contains(&repo.path),
                        "unreadable file keeps pending recovery armed"
                    );
                });
            }
            set_mode(0o600);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), waiting_text);
        }

        // 2. Invalid JSON: TEM-2 is given back and the file is left alone.
        std::fs::write(&file, "{not json").unwrap();
        let (error, _) = poll_for_error(&view, &repo, 2, cx);
        let error = error.expect("the user is told");
        assert!(error.contains("linear-pending-launches.json is not valid JSON"), "{error}");
        assert_eq!(state(&fake, "TEM-2"), "Todo");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{not json");

        // 3. One entry not understood: the readable waiting launch (TEM-1) is
        //    recovered and removed cleanly so it will not launch a second time,
        //    TEM-2 is picked up, and the unreadable entry is preserved verbatim.
        let mut partial = waiting.clone();
        let unknown = json!({ "repoId": repo.id, "agentKind": "future_agent" });
        partial["/unknown"] = unknown.clone();
        std::fs::write(&file, partial.to_string()).unwrap();
        assert_eq!(poll(&view, &repo, 2, cx), None);
        assert_eq!(state(&fake, "TEM-2"), "In Progress");
        let kept: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(kept, json!({ "/unknown": unknown }));
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.first_prompts.values().any(|p| p.contains("RECOVERED_PROMPT_FOR_TEM_1")),
                "readable TEM-1 should resume beside an unknown entry"
            );
        });

        // A subsequent poll does not relaunch TEM-1 now that its entry was removed.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.first_prompts.clear());
        });
        assert_eq!(poll(&view, &repo, 2, cx), None);
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                !core.first_prompts.values().any(|p| p.contains("RECOVERED_PROMPT_FOR_TEM_1")),
                "TEM-1 must not be relaunched once dropped"
            );
        });
        let kept: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(kept, json!({ "/unknown": unknown }));
    }

    #[test]
    fn a_launch_is_on_record_as_unprepared_until_its_script_has_ended() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::Paths::new(dir.path());
        let path = "ssh://box/1";
        let on_record = || {
            let launch = super::load_pending_launches(&paths).remove(path).expect("a record");
            (launch.unprepared, launch.prepare_warning)
        };
        let mut launch = super::PendingLinearLaunch {
            tracker: IssueTracker::Linear,
            repo_id: "r".into(),
            repo_path: "/r".into(),
            worktree_path: path.into(),
            issue_label: "TEM-9".into(),
            issue_title: "Task".into(),
            agent_kind: AgentKind::Claude,
            prompt: String::new(),
            unprepared: true,
            prepare_warning: None,
            jj_bookmark: None,
            comments: 0,
            images_of: None,
            images_warning: None,
            made_from: Default::default(),
            state: super::LaunchState::Unstarted,
            answers_cleaned: true,
            extra: Default::default(),
        };
        let settings = super::PromptSettings::default();
        let images = super::DownloadedImages::fetch(
            std::time::Instant::now(),
            [(
                "/files/1".to_owned(),
                tempest_core::issue::images::IssueImage {
                    name: "shot".into(),
                    url: "/files/1".into(),
                },
            )],
            |_| Ok(PNG.to_vec()),
        );
        let issue = ticket("TEM-9", "me/task");
        let trackers = super::PerTracker {
            linear: LinearIssueProvider::new(LinearClient::new(Auth::new(
                Arc::new(MemoryStore::default()),
                tempest_linear::Endpoints::default(),
            ))),
            ptrack: LinearIssueProvider::new(LinearClient::new(Auth::ptrack(Arc::new(
                MemoryStore::default(),
            )))),
        };
        launch.prompt_without_images(&issue, &images, &settings);
        launch.record_new(&paths).unwrap();

        // The line was lost: it is still to be run.
        let lost = launch.prepare(&paths, &trackers, || {
            assert_eq!(on_record(), (true, None), "on record while it runs");
            Err("lost the line".into())
        });
        let why = "The prepare script could not be run: lost the line";
        assert_eq!(lost, Err(why.to_owned()));
        assert_eq!(on_record(), (true, Some(why.to_owned())));
        // One that failed has ended, and is not run again.
        assert_eq!(launch.prepare(&paths, &trackers, || Ok(Some("It failed".into()))), Ok(()));
        assert_eq!(on_record(), (false, Some("It failed".to_owned())));
        assert_eq!(launch.prepare(&paths, &trackers, || Ok(None)), Ok(()));
        assert_eq!(on_record(), (false, None));

        // One that is not on record is not put there without its mark.
        let mut unrecorded = super::PendingLinearLaunch {
            worktree_path: "ssh://box/2".into(),
            state: super::LaunchState::Unstarted,
            ..launch.clone()
        };
        assert_eq!(unrecorded.prepare(&paths, &trackers, || Ok(None)), Ok(()));
        unrecorded.save_images(&paths, &trackers, &issue, images, &settings, |images| {
            Err(images.unsaved("the disk is full"))
        });
        assert_eq!(super::load_pending_launches(&paths).keys().collect::<Vec<_>>(), [path]);

        // What is on record is still there once it can be read again.
        use std::os::unix::fs::PermissionsExt;
        let file = super::pending_launches_path(&paths);
        let mode = |mode| {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o000);
        assert_eq!(launch.prepare(&paths, &trackers, || Ok(Some("It failed".into()))), Ok(()));
        mode(0o600);
        assert_eq!(on_record(), (false, None));

        // The ticket's images are still to be got, whenever Tempest ends.
        let left = super::load_pending_launches(&paths).remove(path).unwrap();
        assert_eq!(left.images_of, Some(issue.to_linked()));
        assert!(left.prompt.contains("Tempest ended before it was saved"), "{}", left.prompt);
    }

    #[test]
    fn that_an_agent_was_started_is_noted_without_writing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::Paths::new(dir.path());
        let launch = |path: &str, state| super::PendingLinearLaunch {
            tracker: IssueTracker::Linear,
            repo_id: "r".into(),
            repo_path: "/r".into(),
            worktree_path: path.into(),
            issue_label: "TEM-9".into(),
            issue_title: "Task".into(),
            agent_kind: tempest_core::types::AgentKind::Claude,
            prompt: "Do it".into(),
            unprepared: false,
            prepare_warning: None,
            jj_bookmark: None,
            comments: 0,
            images_of: None,
            images_warning: None,
            made_from: Default::default(),
            state,
            answers_cleaned: true,
            extra: Default::default(),
        };
        let marks = || std::fs::read_dir(dir.path().join(super::UNSTARTED_DIR)).unwrap().count();
        let (first, second, here) = ("ssh://box/1", "ssh://box/2", "/w/3");
        let mut first_launch =
            launch(first, super::LaunchState::Marked(super::mark_unstarted(&paths).unwrap()));
        let mut second_launch =
            launch(second, super::LaunchState::Marked(super::mark_unstarted(&paths).unwrap()));
        let mut here_launch = launch(here, super::LaunchState::Unstarted);
        super::update_pending_launches(&paths, |map| {
            map.insert(first.into(), first_launch.clone());
            map.insert(second.into(), second_launch.clone());
            map.insert(here.into(), here_launch.clone());
        })
        .unwrap();
        let assert_started = |expected: &[(&str, Option<bool>)]| {
            let launches = super::load_pending_launches(&paths);
            let started: Vec<_> = launches
                .iter()
                .map(|(path, launch)| (path.as_str(), launch.is_started(&paths)))
                .collect();
            assert_eq!(started, expected);
        };
        let (no, yes) = (Some(false), Some(true));
        assert_started(&[(here, no), (first, no), (second, no)]);
        assert_eq!(marks(), 2);

        // Not even with others on record, so that a full disk is no matter.
        let file = super::pending_launches_path(&paths);
        let written = || {
            let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
            (std::fs::read(&file).unwrap(), modified)
        };
        let before = written();
        first_launch.note_started(&paths);
        assert_eq!(written(), before);
        assert_started(&[(here, no), (first, yes), (second, no)]);

        // If its mark is already gone, the record still stays without rewriting.
        let before = written();
        first_launch.note_started(&paths);
        assert_eq!(written(), before);
        assert_started(&[(here, no), (first, yes), (second, no)]);

        // One here has nothing left to do, and goes.
        here_launch.note_started(&paths);
        assert_started(&[(first, yes), (second, no)]);

        // While the marks cannot be read, nothing is known of either, and
        // neither is forgotten.
        use std::os::unix::fs::PermissionsExt;
        let mode = |mode| {
            let folder = dir.path().join(super::UNSTARTED_DIR);
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o000);
        super::forget_started_launch(&paths, first);
        assert_started(&[(first, None), (second, None)]);
        mode(0o700);

        // One that was not started is not forgotten for having been listed.
        super::forget_started_launch(&paths, first);
        super::forget_started_launch(&paths, second);
        assert_started(&[(second, no)]);
        // Its mark goes with a record.
        super::update_pending_launches(&paths, |map| map.clear()).unwrap();
        assert_eq!((marks(), file.exists()), (0, false));

        // If an agent starts while the marks folder cannot be changed, the
        // launch is recorded as started directly so it can still be listed and
        // forgotten without touching the marks folder.
        second_launch.record_new(&paths).unwrap();
        let orphan_mark = second_launch.state.mark().unwrap();
        mode(0o000);
        second_launch.note_started(&paths);
        assert_started(&[(second, yes)]);
        super::forget_started_launch(&paths, second);
        assert!(!file.exists());
        mode(0o700);
        std::fs::remove_file(super::unstarted_mark(&paths, &orphan_mark)).unwrap();

        // An older host record without a mark, or a launch that could not be
        // recorded before starting, is recorded as started instead of dropped,
        // even when the marks folder is blocked by a file.
        let marks_dir = dir.path().join(super::UNSTARTED_DIR);
        std::fs::remove_dir(&marks_dir).unwrap();
        std::fs::write(&marks_dir, "").unwrap();
        let mut unrecorded = launch(first, super::LaunchState::Unstarted);
        unrecorded.unprepared = true;
        unrecorded.images_of = Some(ticket("TEM-9", "me/task").to_linked());
        unrecorded.note_started(&paths);
        assert_started(&[(first, yes)]);
        let saved = super::load_pending_launches(&paths).remove(first).unwrap();
        assert_eq!(saved.state, super::LaunchState::Started);
        assert!(!saved.unprepared && saved.images_of.is_none());
        super::forget_started_launch(&paths, first);
        assert!(!file.exists());
        std::fs::remove_file(&marks_dir).unwrap();

        // An unreadable pending-launches file is left untouched by updates.
        second_launch.record_new(&paths).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut unrecorded = launch(first, super::LaunchState::Unstarted);
        unrecorded.note_started(&paths);
        super::drop_launch(&paths, second);
        super::forget_started_launch(&paths, second);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_started(&[(second, no)]);
        super::update_pending_launches(&paths, |map| map.clear()).unwrap();
        assert_eq!((marks(), file.exists()), (0, false));

        // For a while the record itself said that an agent was started.
        for (said, is) in [(json!(true), yes), (json!(false), no)] {
            let mut older = launch(first, super::LaunchState::Unstarted).to_json();
            older["started"] = said;
            std::fs::write(&file, json!({ first: older }).to_string()).unwrap();
            assert_started(&[(first, is)]);
        }
        super::forget_started_launch(&paths, first);
        assert_started(&[(first, no)]);
    }

    #[test]
    fn errors_are_news_unless_the_check_before_had_them_all() {
        let mut status = super::RepoPickupStatus::default();
        let mut note = |errors: &[(&str, &str)]| {
            let failed = errors.iter().map(|(id, why)| failed(id, why, None)).collect();
            status.note_errors(None, failed)
        };
        assert!(!note(&[]));
        assert!(note(&[("TEM-1", "no")]));
        assert!(note(&[("TEM-1", "no"), ("TEM-2", "no")]));
        // Else the notice that has both would give way to one with the first.
        assert!(!note(&[("TEM-1", "no")]));
        assert!(note(&[("TEM-1", "not now")]));
        // It is skipped, and then fails as it did before.
        assert!(!note(&[]));
        assert!(note(&[("TEM-1", "not now")]));
        assert!(status.note_errors(Some("No answer".into()), Vec::new()));
        assert!(!status.note_errors(Some("No answer".into()), Vec::new()));
    }

    #[test]
    fn stopping_a_skip_forgets_its_error_without_forgetting_other_errors() {
        let pending_failed = |id: &str, why: &str, worktree: &str| super::FailedTicket {
            id: id.into(),
            shown_id: id.into(),
            why: why.into(),
            kept_branch: None,
            worktree: Some(worktree.into()),
            available: false,
            retry_each_check: true,
        };
        let mut status = super::RepoPickupStatus::default();
        assert!(status.note_errors(
            Some("No answer".into()),
            vec![failed("TEM-1", "no", None), pending_failed("TEM-2", "stuck", "/w/2")],
        ));
        assert!(status.stop_skipping(|skipped| skipped.ticket.id == "TEM-1"));
        // TEM-2 and the check error stayed, so neither is news by itself.
        assert!(
            !status.note_errors(
                Some("No answer".into()),
                vec![pending_failed("TEM-2", "stuck", "/w/2")],
            )
        );
        // TEM-1 was forgotten, so failing with the same error again is news.
        assert!(status.note_errors(None, vec![failed("TEM-1", "no", None)]));

        // A retryable pending launch (`retry_each_check`) is tried on every
        // check rather than skipped, so removing it from `skipped` must not
        // forget its error from `last_errors`.
        let mut status = super::RepoPickupStatus::default();
        assert!(status.note_errors(None, vec![pending_failed("TEM-1", "stuck", "/w/1")]));
        assert!(status.stop_skipping(|s| s.ticket.worktree.as_deref() == Some("/w/1")));
        assert!(!status.has_errors());
        assert!(!status.note_errors(None, vec![pending_failed("TEM-1", "stuck", "/w/1")]));

        // A given-up launch (`!retry_each_check`, even with a worktree path) IS
        // forgotten on expiry, so a later abandoned launch for the same ticket
        // and path still gets its only notice.
        let mut status = super::RepoPickupStatus::default();
        assert!(status.note_errors(
            None,
            vec![failed("TEM-3", "Its agent was not started: no.", Some("/w/3"))],
        ));
        assert!(status.stop_skipping(|s| s.ticket.worktree.as_deref() == Some("/w/3")));
        assert!(status.note_errors(
            None,
            vec![failed("TEM-3", "Its agent was not started: no.", Some("/w/3"))],
        ));

        // A check_error that happens to match a dropped skipped ticket stays
        // remembered.
        let mut status = super::RepoPickupStatus::default();
        assert!(status.note_errors(Some("TEM-1: no".into()), vec![failed("TEM-1", "no", None)]));
        assert!(status.stop_skipping(|s| s.ticket.id == "TEM-1"));
        assert!(!status.note_errors(Some("TEM-1: no".into()), Vec::new()));

        // The cooldown clock advances monotonically, never expires early when
        // readings come from mixed clock sources, and on macOS reads
        // CLOCK_MONOTONIC (which advances while the Mac sleeps, unlike
        // std::time::Instant's CLOCK_UPTIME_RAW).
        let t0 = super::CooldownClock::now();
        let t1 = super::CooldownClock::now();
        assert!(t1.reached(t0));
        let uptime_due =
            super::CooldownClock::Uptime(std::time::Instant::now() + super::FAILURE_COOLDOWN);
        assert!(
            !super::CooldownClock::Continuous(std::time::Duration::from_secs(86_401))
                .reached(uptime_due)
        );
        let continuous_due = super::CooldownClock::Continuous(std::time::Duration::from_secs(300));
        assert!(!super::CooldownClock::Uptime(std::time::Instant::now()).reached(continuous_due));
        #[cfg(target_os = "macos")]
        {
            let super::CooldownClock::Continuous(d0) = t0 else {
                panic!("expected CLOCK_MONOTONIC on macOS");
            };
            let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) }, 0);
            let clock = std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32);
            assert!(clock >= d0 && clock.saturating_sub(d0) < std::time::Duration::from_secs(5));
        }
    }

    fn failed(id: &str, why: &str, worktree: Option<&str>) -> super::FailedTicket {
        let worktree = worktree.map(str::to_owned);
        super::FailedTicket {
            id: id.into(),
            shown_id: id.into(),
            why: why.into(),
            kept_branch: None,
            worktree,
            available: false,
            retry_each_check: false,
        }
    }

    #[test]
    fn overflow_kept_branch_notices_surface_fourth_failure_without_duplicating_first_three() {
        let mut t1 =
            super::FailedTicket::new("TEM-1".into(), "Could not start agent: a".into(), true);
        t1.with_kept_branch("Problem deleting branch me/tem-1 on box: moved".into());
        let t2 = super::FailedTicket::new("TEM-2".into(), "Could not start agent: b".into(), true);
        let mut t3 =
            super::FailedTicket::new("TEM-3".into(), "Could not start agent: c".into(), true);
        t3.with_kept_branch("Problem deleting branch me/tem-3 on box: moved".into());
        let mut t4 =
            super::FailedTicket::new("TEM-4".into(), "Could not start agent: d".into(), true);
        t4.with_kept_branch("Problem deleting branch me/tem-4 on box: moved".into());

        // Without a check-level error, tickets 1..=3 are shown in full in
        // `errors_notice`; only ticket 4 overflows into its own banner line.
        assert_eq!(
            super::overflow_kept_branch_notices(
                IssueTracker::Linear,
                false,
                &[t1.clone(), t2.clone(), t3.clone()]
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            super::overflow_kept_branch_notices(
                IssueTracker::Linear,
                false,
                &[t1.clone(), t2.clone(), t3.clone(), t4.clone()]
            ),
            vec!["Linear issue TEM-4: Problem deleting branch me/tem-4 on box: moved".to_owned()]
        );

        // With a check-level error occupying slot 0, ticket 3 also overflows.
        assert_eq!(
            super::overflow_kept_branch_notices(IssueTracker::Linear, true, &[t1, t2, t3, t4]),
            vec![
                "Linear issue TEM-3: Problem deleting branch me/tem-3 on box: moved".to_owned(),
                "Linear issue TEM-4: Problem deleting branch me/tem-4 on box: moved".to_owned(),
            ]
        );
    }

    #[test]
    fn an_error_is_shown_for_as_long_as_its_ticket_is_skipped() {
        let mut status = super::RepoPickupStatus::default();
        let ids = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect();
        let shown = |status: &super::RepoPickupStatus| status.error_text().unwrap_or_default();
        assert!(!status.has_errors() && status.error_text().is_none());
        let first = vec![failed("TEM-1", "no\nroom", None), failed("TEM-2", "no", None)];
        status.note_errors(Some("No answer".into()), first);
        assert_eq!(shown(&status), "No answer\nTEM-1: no\n    room\nTEM-2: no");

        // The next check has an answer, and another ticket fails. One that
        // fails again keeps its place.
        status.note_errors(None, vec![failed("TEM-3", "no", None), failed("TEM-1", "why", None)]);
        assert_eq!(shown(&status), "TEM-1: why\nTEM-2: no\nTEM-3: no");
        assert!(status.has_errors());

        // One the tracker did not take back is not among those available, which
        // does not say that anyone else took it.
        status.note_available(&ids(&["TEM-1", "TEM-3"]));
        status.note_available(&ids(&["TEM-3"]));
        assert_eq!(shown(&status), "TEM-2: no\nTEM-3: no");
        // Now it is, and TEM-3 no longer.
        status.note_available(&ids(&["TEM-2"]));
        assert_eq!(shown(&status), "TEM-2: no");

        let due_at = status.skipped[0].due_at;
        let almost = due_at.before(std::time::Duration::from_millis(1));
        assert!(!status.stop_skipping(|ticket| ticket.is_due(almost)));
        assert!(status.stop_skipping(|ticket| ticket.is_due(due_at)));
        assert!(!status.has_errors());
    }

    #[test]
    fn a_ticket_that_was_given_back_can_be_taken_before_a_check_has_seen_it() {
        let tracker = IssueTracker::Linear;
        let denied = |is: bool| is.then(|| "denied".to_owned()).into_iter().collect::<Vec<_>>();
        let given_back = |id: &str, restorable, is_denied| {
            let errors = denied(is_denied);
            super::FailedTicket::given_back(id.into(), tracker, "no".into(), restorable, errors)
        };
        let gave_way = |id: &str, restorable, is_denied| {
            let (what, left) = ("no room".into(), Some("a branch is left".into()));
            let errors = denied(is_denied);
            super::failed_in_giving_way(id.into(), tracker, what, left, restorable, errors).unwrap()
        };
        let mut status = super::RepoPickupStatus::default();
        let tickets = vec![
            given_back("TEM-1", true, false),
            given_back("TEM-2", true, true),
            given_back("TEM-3", false, false),
            gave_way("TEM-4", true, false),
            gave_way("TEM-5", true, true),
            gave_way("TEM-6", false, false),
        ];
        status.note_errors(None, tickets);
        status.note_available(&Default::default());
        let kept: Vec<&str> = status.skipped.iter().map(|it| it.ticket.id.as_str()).collect();
        assert_eq!(kept, ["TEM-2", "TEM-3", "TEM-5", "TEM-6"], "these can still be claimed");
    }

    #[test]
    fn a_ticket_is_begun_by_hand_in_a_worktree_it_did_not_fail_with() {
        let begun = |worktree: Option<&str>, linked: &[(&str, &str)]| {
            let linked: Vec<_> =
                linked.iter().map(|(path, id)| ((*path).to_owned(), (*id).to_owned())).collect();
            let ticket = failed("TEM-1", "no", worktree);
            let due_at = super::CooldownClock::now().after(super::FAILURE_COOLDOWN);
            super::SkippedTicket { ticket, due_at, seen_available: false }.is_begun_in(&linked)
        };
        assert!(!begun(None, &[]) && !begun(None, &[("/w/2", "TEM-2")]));
        assert!(begun(None, &[("/w/2", "TEM-2"), ("/w/1", "TEM-1")]));
        assert!(!begun(Some("/w/1"), &[("/w/1", "TEM-1")]), "its agent is still to start");
        assert!(begun(Some("/w/1"), &[("/w/1", "TEM-1"), ("/w/again", "TEM-1")]));
    }

    /// Have the repository checked as it is every minute, and wait for the end.
    /// Returns what is shown of what went wrong, there and in the sidebar.
    fn check_again(
        view: &gpui_kit::Entity<AppView>,
        repo: &SourceRepo,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> Option<String> {
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        wait_for_poll(view, repo, cx);
        shown_errors(view, repo, cx)
    }

    fn shown_errors(
        view: &gpui_kit::Entity<AppView>,
        repo: &SourceRepo,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> Option<String> {
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let error = core.linear_auto.status[&repo.path].error_text();
            let has_error = error.is_some();
            assert_eq!(
                core.linear_auto_toggle_state(&repo.path),
                LinearAutoToggleState::Enabled { globally_paused: false, has_error }
            );
            error
        })
    }

    /// A ticket that fails, as its team has no status to move it to.
    fn add_failing_issue(fake: &FakeLinear, team: &str) {
        let mut states = tempest_linear::fake::default_team_states(team);
        states.retain(|state| state["name"] != "In Progress");
        fake.set_team_states(team, states);
        add_issue(fake, &format!("{team}-1"), "Fix it", &[]);
    }

    #[gpui_kit::test]
    fn why_a_ticket_failed_is_shown_until_it_is_tried_again_or_begun_by_hand(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (fake, repo) = connect(&view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let notice = |cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, _| {
                let told = core.notice.as_deref().map(str::to_owned);
                core.notice.clear();
                told
            })
        };
        add_failing_issue(&fake, "API");
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let why = error.expect("it failed");
        assert!(why.starts_with("API-1: Linear team API has no "), "{why}");
        let told = Some(format!("Linear auto-pickup for {}: {why}", repo.name));
        assert_eq!(notice(cx), told);

        // The checks that skip it still show why, and say nothing more of it.
        for _ in 0..2 {
            assert_eq!(check_again(&view, &repo, cx).as_ref(), Some(&why));
            assert_eq!(notice(cx), None);
        }

        // Its time is up, which takes no check to be seen.
        core.update(cx, |core, cx| {
            let status = core.linear_auto.status.get_mut(&repo.path).unwrap();
            status.skipped[0].due_at = status.skipped[0].due_at.before(super::FAILURE_COOLDOWN);
            core.poll_linear_auto(cx);
            assert!(core.linear_auto.in_flight_repos.is_empty(), "it was checked just now");
        });
        assert_eq!(shown_errors(&view, &repo, cx), None);
        // It fails as before, and that is news again.
        assert_eq!(check_again(&view, &repo, cx).as_ref(), Some(&why));
        assert_eq!(notice(cx), told);

        // Someone makes a worktree for it, which takes the only place.
        core.update(cx, |core, _| {
            let manager = core.manager.clone().unwrap();
            let mut manager = manager.lock();
            let issue = ticket("API-1", "me/api-1");
            let made = manager.create_worktree_from_issue(&repo.id, None, None, &issue).unwrap();
            core.issue_links.insert(made.worktree.path, issue.to_linked());
            core.worktrees.insert(repo.id.clone(), manager.worktrees(&repo.id));
        });
        assert_eq!(check_again(&view, &repo, cx), None);
        assert_eq!(notice(cx), None);
    }

    #[gpui_kit::test]
    fn a_ticket_that_fails_again_is_told_of_even_when_no_check_ran_while_it_was_skipped(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (fake, repo) = connect(&view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let notice = |cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, _| {
                let told = core.notice.as_deref().map(str::to_owned);
                core.notice.clear();
                told
            })
        };
        add_failing_issue(&fake, "API");
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let why = error.expect("it failed");
        let told = Some(format!("Linear auto-pickup for {}: {why}", repo.name));
        assert_eq!(notice(cx), told);

        // 1. Sleep / no check ran while it was skipped: expiring directly in
        //    poll_linear_repo still makes the next failure news.
        core.update(cx, |core, _| {
            let status = core.linear_auto.status.get_mut(&repo.path).unwrap();
            status.skipped[0].due_at = status.skipped[0].due_at.before(super::FAILURE_COOLDOWN);
        });
        assert_eq!(check_again(&view, &repo, cx).as_ref(), Some(&why));
        assert_eq!(notice(cx), told);

        // 2. Pickup is paused for more than five minutes: no check runs while
        //    paused, and unpausing tells of the failure again.
        core.update(cx, |core, cx| {
            core.set_auto_pickup_paused(IssueTracker::Linear, true, cx);
            let status = core.linear_auto.status.get_mut(&repo.path).unwrap();
            status.skipped[0].due_at = status.skipped[0].due_at.before(super::FAILURE_COOLDOWN);
            core.poll_linear_auto(cx);
            assert!(core.linear_auto.in_flight_repos.is_empty(), "paused");
            assert_eq!(core.linear_auto.status[&repo.path].error_text(), None);
        });
        core.update(cx, |core, cx| {
            core.set_auto_pickup_paused(IssueTracker::Linear, false, cx);
        });
        wait_for_poll(&view, &repo, cx);
        assert_eq!(shown_errors(&view, &repo, cx).as_ref(), Some(&why));
        assert_eq!(notice(cx), told);

        // 3. Global limit on active agents is reached with no pending launch:
        //    the early return clears check_error and last_errors while keeping
        //    the skipped ticket's error shown until its five minutes are up.
        core.update(cx, |core, cx| {
            assert!(core.linear_auto.recovered_on_startup.contains(&repo.path));
            assert!(!core.linear_auto.has_pending_launches.contains(&repo.path));
            core.hosted.insert("a".into(), hosted_agent(Some("working")));
            core.config.max_concurrent_agents = Some(1);
            let status = core.linear_auto.status.get_mut(&repo.path).unwrap();
            status.check_error = Some("Stale error".into());
            core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            assert!(core.linear_auto.in_flight_repos.is_empty(), "returned early at cap");
            let status = &core.linear_auto.status[&repo.path];
            assert!(status.waiting.as_deref().is_some_and(|w| w.contains("1 of 1")));
            assert_eq!(status.check_error, None);
            assert_eq!(status.error_text().as_ref(), Some(&why));
        });
        assert_eq!(notice(cx), None);
        core.update(cx, |core, _| {
            core.hosted.insert("a".into(), hosted_agent(Some("idle")));
            let status = core.linear_auto.status.get_mut(&repo.path).unwrap();
            status.skipped[0].due_at = status.skipped[0].due_at.before(super::FAILURE_COOLDOWN);
        });
        assert_eq!(check_again(&view, &repo, cx).as_ref(), Some(&why));
        assert_eq!(notice(cx), told);
    }

    #[gpui_kit::test]
    fn a_launch_that_cannot_be_resumed_is_not_told_of_in_every_check(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (fake, repo) = connect(&view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let notice = |cx: &mut gpui_kit::VisualTestContext| {
            core.update(cx, |core, _| {
                let told = core.notice.as_deref().map(str::to_owned);
                core.notice.clear();
                told
            })
        };
        add_failing_issue(&fake, "API");
        let host_wt = "ssh://box/work";
        core.update(cx, |core, _| {
            let left = json!({
                host_wt: {
                    "repoId": repo.id,
                    "repoPath": repo.path,
                    "worktreePath": host_wt,
                    "issueLabel": "TEM-9",
                    "issueTitle": "Pending task",
                    "agentKind": "claude",
                    "prompt": "Go on with it",
                }
            });
            std::fs::write(super::pending_launches_path(&core.paths), left.to_string()).unwrap();
            core.linear_auto.has_pending_launches.insert(repo.path.clone());
        });

        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let first = error.expect("pending launch and API-1 both failed");
        assert!(first.contains("TEM-9: Could not resume pending agent:"), "{first}");
        assert!(first.contains("API-1: Linear team API has no "), "{first}");
        assert!(notice(cx).is_some(), "told on first check");

        // Next checks try the pending launch again and get the same error,
        // without showing a new notice.
        for _ in 0..2 {
            assert_eq!(check_again(&view, &repo, cx).as_ref(), Some(&first));
            assert_eq!(notice(cx), None);
        }

        // Expiring API-1 does not cause the still-failing pending launch to
        // re-notify when API-1 is no longer available.
        fake.set_issue_state("API-1", "Done");
        core.update(cx, |core, _| {
            let status = core.linear_auto.status.get_mut(&repo.path).unwrap();
            let api = status.skipped.iter_mut().find(|s| s.ticket.id == "API-1").unwrap();
            api.due_at = api.due_at.before(super::FAILURE_COOLDOWN);
        });
        let shown = check_again(&view, &repo, cx).expect("TEM-9 still fails");
        assert!(shown.starts_with("TEM-9: Could not resume pending agent:"), "{shown}");
        assert!(!shown.contains("API-1"), "{shown}");
        assert_eq!(notice(cx), None);

        // Pausing for more than five minutes still does not make the unchanged
        // pending-launch error announce itself again on resume.
        core.update(cx, |core, cx| {
            core.set_auto_pickup_paused(IssueTracker::Linear, true, cx);
            let status = core.linear_auto.status.get_mut(&repo.path).unwrap();
            status.skipped[0].due_at = status.skipped[0].due_at.before(super::FAILURE_COOLDOWN);
            core.poll_linear_auto(cx);
            assert!(core.linear_auto.in_flight_repos.is_empty(), "paused");
            assert_eq!(core.linear_auto.status[&repo.path].error_text(), None);
        });
        core.update(cx, |core, cx| {
            core.set_auto_pickup_paused(IssueTracker::Linear, false, cx);
        });
        wait_for_poll(&view, &repo, cx);
        assert_eq!(shown_errors(&view, &repo, cx).as_ref(), Some(&shown));
        assert_eq!(notice(cx), None);

        // A second linked worktree for TEM-9 matches `is_begun_in`, which drops
        // the skipped entry before recovery retries the pending launch; the
        // unchanged failure must still not re-notify on every poll.
        core.update(cx, |core, _| {
            let manager = core.manager.clone().unwrap();
            let mut manager = manager.lock();
            let issue = ticket("TEM-9", "me/tem-9");
            let made = manager.create_worktree_from_issue(&repo.id, None, None, &issue).unwrap();
            core.issue_links.insert(made.worktree.path, issue.to_linked());
            core.worktrees.insert(repo.id.clone(), manager.worktrees(&repo.id));
        });
        for _ in 0..2 {
            assert_eq!(check_again(&view, &repo, cx).as_ref(), Some(&shown));
            assert_eq!(notice(cx), None);
        }
    }

    #[gpui_kit::test]
    fn why_a_ticket_failed_is_not_shown_once_it_is_taken_elsewhere(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (fake, repo) = connect(&view, cx);
        add_failing_issue(&fake, "API");
        add_failing_issue(&fake, "WEB");
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let both = error.expect("both failed");
        let (_, web) = both.split_once('\n').expect("a line for each");
        assert!(both.starts_with("API-1: ") && web.starts_with("WEB-1: "), "{both}");
        assert_eq!(check_again(&view, &repo, cx).as_ref(), Some(&both));
        fake.set_issue_state("API-1", "Done");
        assert_eq!(check_again(&view, &repo, cx).as_deref(), Some(web));

        // Nor if that is before any check has looked for it again.
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        assert_eq!(error.as_deref(), Some(web));
        fake.set_issue_state("WEB-1", "Done");
        assert_eq!(check_again(&view, &repo, cx), None);
    }

    #[gpui_kit::test]
    fn check_now_during_a_check_retries_the_ticket_that_failed_in_it(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (fake, repo) = connect(&view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());

        // Team API has "Working" rather than the default "In Progress", so the
        // first check will fail on API-1.
        fake.set_team_states(
            "API",
            vec![
                json!({ "id": "api-todo", "name": "Todo", "type": "unstarted", "position": 0.0 }),
                json!({ "id": "api-working", "name": "Working", "type": "started", "position": 1.0 }),
                json!({ "id": "api-done", "name": "Done", "type": "completed", "position": 2.0 }),
            ],
        );
        add_issue(&fake, "API-1", "Fix it", &[]);

        let (at_tx, at_rx) = futures::channel::oneshot::channel();
        fake.before_answering("query IssueWithStates(", move || {
            let _ = at_tx.send(());
        });

        let mid_ran = Arc::new(AtomicBool::new(false));
        let mid_ran_task = mid_ran.clone();
        let repo_path = repo.path.clone();
        core.update(cx, |core, cx| {
            core.repo_settings.entry(repo.path.clone()).or_default().linear =
                Some(LinearRepoConfig { auto_pickup: Some(true), ..Default::default() });
            // While the first check is in flight at IssueWithStates, fix the
            // target status and request Check Now (followed by a non-forgetting
            // trigger such as an archive, which must not downgrade it).
            cx.spawn(async move |this, cx| {
                let _ = at_rx.await;
                let _ = this.update(cx, |core, cx| {
                    assert!(core.linear_auto.in_flight_repos.contains(&repo_path));
                    core.repo_settings.entry(repo_path.clone()).or_default().linear =
                        Some(LinearRepoConfig {
                            auto_pickup: Some(true),
                            in_progress_status: Some("Working".into()),
                            ..Default::default()
                        });
                    core.trigger_linear_pickup_for_repo(&repo_path, true, cx);
                    core.trigger_linear_pickup_for_repo(&repo_path, false, cx);
                    assert_eq!(core.linear_auto.due_now.get(&repo_path), Some(&true));
                    mid_ran_task.store(true, Ordering::SeqCst);
                });
            })
            .detach();
            core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
        });
        wait_for_poll(&view, &repo, cx);
        assert!(mid_ran.load(Ordering::SeqCst), "mid-check trigger ran");

        assert_eq!(state(&fake, "API-1"), "Working");
        assert_eq!(shown_errors(&view, &repo, cx), None);
        let claim_lookups = fake
            .requests()
            .iter()
            .filter(|req| req.body.contains("query IssueWithStates("))
            .count();
        assert_eq!(claim_lookups, 2, "the queued Check Now must retry API-1");
        core.read_with(cx, |core, _| {
            assert!(core.active_ticket_identifiers(&repo.id).contains("API-1"));
        });
    }

    #[gpui_kit::test]
    fn queued_rechecks_during_a_check_honor_forget_errors_toggle_and_pause(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (fake, repo) = connect(&view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        add_failing_issue(&fake, "API");

        let count =
            |needle: &str| fake.requests().iter().filter(|req| req.body.contains(needle)).count();

        // Run `while_running` on AppCore after the check reaches IssueWithStates
        // (so it fails on API-1) and before its completion callback runs, then
        // wait for all queued checks to finish.
        fn run_during_check(
            view: &gpui_kit::Entity<AppView>,
            core: &gpui_kit::Entity<super::AppCore>,
            fake: &FakeLinear,
            repo: &SourceRepo,
            cx: &mut gpui_kit::VisualTestContext,
            while_running: impl FnOnce(&mut super::AppCore, &mut gpui_kit::Context<super::AppCore>)
            + 'static,
        ) {
            let (at_tx, at_rx) = futures::channel::oneshot::channel();
            fake.before_answering("query IssueWithStates(", move || {
                let _ = at_tx.send(());
            });
            let mid_ran = Arc::new(AtomicBool::new(false));
            let mid_ran_task = mid_ran.clone();
            let repo_path = repo.path.clone();
            core.update(cx, |core, cx| {
                cx.spawn(async move |this, cx| {
                    let _ = at_rx.await;
                    let _ = this.update(cx, |core, cx| {
                        assert!(core.linear_auto.in_flight_repos.contains(&repo_path));
                        while_running(core, cx);
                        mid_ran_task.store(true, Ordering::SeqCst);
                    });
                })
                .detach();
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
            wait_for_poll(view, repo, cx);
            assert!(mid_ran.load(Ordering::SeqCst), "mid-check action ran");
        }

        core.update(cx, |core, _| {
            let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
            settings.linear = Some(LinearRepoConfig {
                auto_pickup: Some(true),
                max_concurrent: Some(1),
                ..Default::default()
            });
            core.manager
                .as_ref()
                .unwrap()
                .lock()
                .save_repo_settings(&repo.path, &settings)
                .unwrap();
            core.repo_settings.insert(repo.path.clone(), settings);
        });

        // 1. A non-forgetting recheck (such as after archiving a worktree)
        //    queued during a check must still skip the ticket that failed in it.
        let repo_path = repo.path.clone();
        run_during_check(&view, &core, &fake, &repo, cx, move |core, cx| {
            core.trigger_linear_pickup_for_repo(&repo_path, false, cx);
        });
        assert_eq!(count("query Issues("), 2, "the queued recheck ran");
        assert_eq!(count("query IssueWithStates("), 1, "API-1 stayed skipped");
        assert!(
            shown_errors(&view, &repo, cx)
                .is_some_and(|err| err.starts_with("API-1: Linear team API has no ")),
            "API-1's error must remain shown"
        );

        // 2. A non-forgetting trigger followed by Check Now during a check
        //    upgrades the queued recheck to forget errors and retry API-1.
        let before_claims = count("query IssueWithStates(");
        let repo_path = repo.path.clone();
        run_during_check(&view, &core, &fake, &repo, cx, move |core, cx| {
            core.trigger_linear_pickup_for_repo(&repo_path, false, cx);
            core.trigger_linear_pickup_for_repo(&repo_path, true, cx);
        });
        assert_eq!(count("query IssueWithStates(") - before_claims, 2);

        // 3. Toggling pickup off and back on in the sidebar during a check also
        //    retries the ticket that failed in the running check.
        let before_claims = count("query IssueWithStates(");
        let repo_path = repo.path.clone();
        run_during_check(&view, &core, &fake, &repo, cx, move |core, cx| {
            core.set_repo_linear_auto_pickup(repo_path.clone(), false, cx).unwrap();
            core.set_repo_linear_auto_pickup(repo_path, true, cx).unwrap();
        });
        eventually(cx, "sidebar auto-pickup save finishes", |cx| {
            core.read_with(cx, |core, _| !core.linear_auto.saving_auto_pickup.contains(&repo.path))
        });
        assert_eq!(count("query IssueWithStates(") - before_claims, 2);

        // 4. Pausing after requesting Check Now during a check keeps the
        //    running check's failure instead of wiping it while paused.
        let before_claims = count("query IssueWithStates(");
        let repo_path = repo.path.clone();
        run_during_check(&view, &core, &fake, &repo, cx, move |core, cx| {
            core.trigger_linear_pickup_for_repo(&repo_path, true, cx);
            core.set_auto_pickup_paused(IssueTracker::Linear, true, cx);
        });
        assert_eq!(count("query IssueWithStates(") - before_claims, 1);
        core.read_with(cx, |core, _| {
            assert!(
                core.linear_auto.status[&repo.path]
                    .error_text()
                    .is_some_and(|err| err.starts_with("API-1: Linear team API has no ")),
                "pausing must preserve the error from the finished check"
            );
            assert!(!core.linear_auto.due_now.contains_key(&repo.path));
        });
    }

    #[gpui_kit::test]
    fn why_an_agent_could_not_be_started_is_not_shown_once_its_worktree_waits_no_longer(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let (_fake, repo) = connect(&view, cx);
        assert_eq!(poll(&view, &repo, 1, cx), None);
        let gone = format!("{}-gone", scratch.worktree);
        let given_up = format!("{}-given-up", scratch.worktree);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let pending = |id: &str, path: &str| {
                    json!({
                        "repoId": repo.id, "repoPath": repo.path, "worktreePath": path,
                        "issueLabel": id, "issueTitle": "Task", "agentKind": "claude",
                        "prompt": "Go on with it", "answersCleaned": true,
                    })
                };
                let left = json!({
                    &scratch.worktree: pending("TEM-1", &scratch.worktree),
                    &gone: pending("TEM-2", &gone),
                });
                std::fs::write(super::pending_launches_path(&core.paths), left.to_string())
                    .unwrap();
                core.linear_auto.has_pending_launches.insert(repo.path.clone());
                let status = core.linear_auto.status.get_mut(&repo.path).unwrap();
                let why = "Could not resume pending agent: no";
                let failed = [
                    failed("TEM-1", why, Some(&scratch.worktree)),
                    failed("TEM-2", why, Some(&gone)),
                    failed("TEM-3", "Its agent was not started: no.", Some(&given_up)),
                ];
                status.note_errors(None, failed.into());
            });
        });
        // The first is started and the second is gone. Nobody hears of the
        // third again.
        assert_eq!(
            check_again(&view, &repo, cx).as_deref(),
            Some("TEM-3: Its agent was not started: no.")
        );
        let told = view.read_with(cx, |app, cx| app.core_notice(cx)).unwrap_or_default();
        assert!(told.starts_with("Resumed agent for Linear issue TEM-1 "), "{told}");
    }

    #[test]
    fn a_notice_has_the_first_errors_and_names_every_other_ticket() {
        let tickets: Vec<String> = (1..=5).map(|n| format!("TEM-{n}")).collect();
        let mut errors: Vec<String> = tickets.iter().map(|id| format!("{id}: no\nroom")).collect();
        let listed = |ids: &[&str]| {
            ids.iter().map(|id| format!("{id}: no\n    room")).collect::<Vec<_>>().join("\n")
        };
        let three = listed(&["TEM-1", "TEM-2", "TEM-3"]);
        assert_eq!(super::errors_notice(&errors[..3], &tickets[..3]), three);
        assert_eq!(
            super::errors_notice(&errors, &tickets),
            format!("{three}\nAlso failed: TEM-4, TEM-5.")
        );
        // The error that ended the check is not in the list of tickets.
        errors.insert(0, "No answer".to_owned());
        let two = listed(&["TEM-1", "TEM-2"]);
        assert_eq!(super::errors_notice(&errors[..3], &tickets[..2]), format!("No answer\n{two}"));
        assert_eq!(
            super::errors_notice(&errors, &tickets),
            format!("No answer\n{two}\nAlso failed: TEM-3, TEM-4, TEM-5.")
        );
    }

    #[gpui_kit::test]
    fn a_ticket_whose_claim_is_refused_is_named_and_tried_again(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (fake, repo) = connect(&view, cx);
        // Another ticket fails in the same check, for a reason of its own.
        let mut states = tempest_linear::fake::default_team_states("API");
        states.retain(|state| state["name"] != "In Progress");
        fake.set_team_states("API", states);
        for id in ["API-1", "TEM-1", "TEM-2"] {
            add_issue(&fake, id, "Fix it", &[]);
        }
        fake.set_update_error(Some("Write permission denied"));
        let (error, _) = poll_for_error(&view, &repo, 5, cx);

        // The check ends at the refusal: TEM-2 is not tried.
        let error = error.expect("two failed");
        let lines: Vec<&str> = error.lines().collect();
        assert_eq!(lines.len(), 2, "{error}");
        assert!(lines[0].starts_with("TEM-1: "), "{error}");
        assert!(lines[0].contains("Write permission denied"), "{error}");
        assert!(lines[1].starts_with("API-1: Linear team API has no "), "{error}");
        assert_eq!(
            view.read_with(cx, |app, cx| app.core_notice(cx)),
            Some(format!("Linear auto-pickup for {}: {error}", repo.name))
        );

        // The refused ticket does not have to wait before it is tried again.
        view.read_with(cx, |app, cx| {
            let skipped = &app.core.read(cx).linear_auto.status[&repo.path].skipped;
            let skipped: Vec<&str> = skipped.iter().map(|it| it.ticket.id.as_str()).collect();
            assert_eq!(skipped, ["API-1"]);
        });
    }

    #[gpui_kit::test]
    fn every_ticket_that_failed_is_told_of_beside_one_picked_up(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (fake, repo) = connect(&view, cx);
        // Teams without the status a ticket is moved to when it is taken, in
        // the order their tickets are tried.
        let teams = ["API", "ENG", "OPS", "QA", "WEB"];
        for team in teams {
            let mut states = tempest_linear::fake::default_team_states(team);
            states.retain(|state| state["name"] != "In Progress");
            fake.set_team_states(team, states);
            add_issue(&fake, &format!("{team}-1"), "Fix it", &[]);
        }
        add_issue(&fake, "TEM-1", "Fix it", &[]);
        let (error, _) = poll_for_error(&view, &repo, 5, cx);
        assert_eq!(state(&fake, "TEM-1"), "In Progress");

        // Settings has them all, however many there are.
        let error = error.expect("five failed");
        let lines: Vec<&str> = error.lines().collect();
        assert_eq!(lines.len(), 5, "{error}");
        for (line, team) in lines.iter().zip(teams) {
            assert!(line.starts_with(&format!("{team}-1: Linear team {team} has no ")), "{line}");
        }
        assert_eq!(
            view.read_with(cx, |app, cx| app.core_notice(cx)).as_deref(),
            Some(
                format!(
                    "Picked up Linear issue TEM-1 (Task) in {name}.\nLinear auto-pickup for \
                     {name}: {}\nAlso failed: QA-1, WEB-1.",
                    lines[..3].join("\n"),
                    name = repo.name
                )
                .as_str()
            )
        );
    }

    #[gpui_kit::test]
    fn global_agent_limit_counts_only_active_agents_and_says_why_pickup_waits(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-1", "Task", "Fix it", "me/tem-1"));
        connect_fake_linear(&fake, &view, cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // Two busy agents fill a limit of 2; idle and finished ones do not count.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.hosted.insert("a".into(), hosted_agent(Some("working")));
                core.hosted.insert("b".into(), hosted_agent(Some("blocked")));
                core.hosted.insert("c".into(), hosted_agent(Some("idle")));
                core.hosted.insert("d".into(), hosted_agent(Some("done")));
                assert_eq!(core.active_agent_count(), 2);
                core.config.max_concurrent_agents = Some(2);
                core.repo_settings.entry(repo.path.clone()).or_default().linear =
                    Some(LinearRepoConfig { auto_pickup: Some(true), ..Default::default() });
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "pickup reports it is waiting for an agent slot", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.linear_auto.status.get(&repo.path).is_some_and(|s| {
                        s.waiting.as_deref().is_some_and(|w| w.contains("2 of 2"))
                            && !s.has_errors()
                    })
            })
        });
        assert_eq!(fake.issue_state("TEM-1").as_deref(), Some("Todo"), "nothing claimed");

        // Once one busy agent goes idle there is room, and the note clears.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.hosted.insert("a".into(), hosted_agent(Some("idle")));
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "ticket picked up once a slot frees", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_ticket_identifiers(&repo.id).contains("TEM-1")
            })
        });
        view.read_with(cx, |app, cx| {
            let status = app.core.read(cx).linear_auto.status.get(&repo.path).cloned().unwrap();
            assert_eq!(status.waiting, None);
        });
    }

    #[gpui_kit::test]
    fn pickup_avoids_branch_names_git_refuses_beside_the_ones_there(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-1", "Under a branch", "", "me/tem-1"));
        fake.add_issue(issue_json("TEM-2", "Over a branch", "", "you/tem-2"));
        fake.add_issue(issue_json("TEM-3", "Lock file", "", "topic.lock/fix"));
        connect_fake_linear(&fake, &view, cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo.path)
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap()
        };
        // Checked out in a worktree of the same name, as Tempest makes them.
        git(&["worktree", "add", "-q", "-b", "me", "../me"]);
        git(&["branch", "you/tem-2/old"]);

        let worktree_root = scratch.config.join("worktrees").to_string_lossy().into_owned();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut manager = core.manager.as_ref().unwrap().lock();
                let mut config = manager.config().clone();
                config.worktree_root.clone_from(&worktree_root);
                manager.save_config(config).unwrap();
                drop(manager);
                core.config.worktree_root = worktree_root;
                let settings = core.repo_settings.entry(repo.path.clone()).or_default();
                settings.linear = Some(LinearRepoConfig {
                    auto_pickup: Some(true),
                    max_concurrent: Some(3),
                    ..Default::default()
                });
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "all three tickets picked up", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let status = core.linear_auto.status.get(&repo.path);
                assert_eq!(status.and_then(|status| status.error_text()), None);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_ticket_identifiers(&repo.id).len() == 3
            })
        });
        let branches = git(&["branch", "--format=%(refname:short)"]);
        for branch in ["tem-1-under-a-branch", "you/tem-2-2", "tem-3-lock-file"] {
            assert!(branches.lines().any(|line| line == branch), "{branch} in {branches}");
        }
    }

    #[gpui_kit::test]
    fn auto_pickup_respects_concurrency_custom_statuses_and_archives_to_done(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.set_team_states(
            "TEM",
            vec![
                json!({ "id": "s-backlog", "name": "Backlog", "type": "backlog", "position": 0.0 }),
                json!({ "id": "s-ready", "name": "Ready", "type": "unstarted", "position": 1.0 }),
                json!({ "id": "s-working", "name": "Working", "type": "started", "position": 2.0 }),
                json!({ "id": "s-shipped", "name": "Shipped", "type": "completed", "position": 3.0 }),
            ],
        );
        let mk = |id: &str, title: &str, priority: u8, state_id: &str, state_name: &str| {
            let mut issue = issue_json(id, title, &format!("Fix {title}"), &format!("me/{id}"));
            issue["priority"] = json!(priority);
            issue["state"] = json!({ "id": state_id, "name": state_name, "type": "unstarted" });
            issue
        };
        fake.add_issue(mk("TEM-1", "Medium task", 2, "s-ready", "Ready"));
        fake.add_issue(mk("TEM-2", "Urgent task", 1, "s-ready", "Ready"));
        fake.add_issue(mk("TEM-3", "Low task", 3, "s-ready", "Ready"));
        fake.add_issue(mk("TEM-4", "Backlog task", 1, "s-backlog", "Backlog"));
        fake.add_issue(mk("OPS-1", "Other team task", 1, "state-ops-todo", "Ready"));
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // Configure global Linear instructions as well as repository-specific ones.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.linear_auto_pickup_instructions =
                    Some("Always open a draft PR.".into());
            });
        });

        // Configure Linear statuses & automatic pickup through Repository Settings.
        view.update_in(cx, |app, window, cx| {
            app.open_repo_settings(repo.clone(), window, cx);
        });
        eventually(cx, "Linear teams loaded for Repository Settings", |cx| {
            view.read_with(cx, |app, cx| {
                matches!(app.core.read(cx).linear_auto.teams.linear, Some(Ok(ref teams)) if !teams.is_empty())
            })
        });
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState {
                dialog: Dialog::RepoSettings { draft, tracker_inputs, .. },
                ..
            }) = &mut app.dialog
            else {
                panic!("Repository Settings dialog expected");
            };
            let cfg = draft.linear.get_or_insert_with(Default::default);
            cfg.auto_pickup = Some(true);
            cfg.max_concurrent = Some(2);
            let linear = &tracker_inputs.linear;
            linear.team_key.update(cx, |i, cx| i.set_value("TEM", window, cx));
            linear.available_status.update(cx, |i, cx| i.set_value("Ready", window, cx));
            linear.in_progress_status.update(cx, |i, cx| i.set_value("Working", window, cx));
            linear.done_status.update(cx, |i, cx| i.set_value("Shipped", window, cx));
            linear.extra_prompt.update(cx, |t, cx| t.set_value("Run cargo test.", window, cx));
            app.submit_dialog(window, cx);
        });

        // Saving Repository Settings immediately triggers pickup of up to 2 tickets.
        eventually(cx, "two highest-priority Ready tickets picked up", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_ticket_identifiers(&repo.id).len() == 2
            })
        });

        let active_ids =
            view.read_with(cx, |app, cx| app.core.read(cx).active_ticket_identifiers(&repo.id));
        assert!(active_ids.contains("TEM-2"), "urgent ticket picked up: {active_ids:?}");
        assert!(active_ids.contains("TEM-1"), "second highest picked up: {active_ids:?}");
        assert!(!active_ids.contains("TEM-3"), "capped at 2 concurrent");
        assert!(!active_ids.contains("TEM-4"), "backlog ticket ignored");
        assert!(!active_ids.contains("OPS-1"), "other team ticket ignored");

        assert_eq!(fake.issue_state("TEM-2").as_deref(), Some("Working"));
        assert_eq!(fake.issue_state("TEM-1").as_deref(), Some("Working"));
        assert_eq!(fake.issue_state("TEM-3").as_deref(), Some("Ready"));
        assert_eq!(fake.issue_state("TEM-4").as_deref(), Some("Backlog"));

        // Prompt includes quoted content, auto-pickup guidance, and extra instructions.
        let tem2_wt = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let wt = core
                .worktrees
                .get(&repo.id)
                .unwrap()
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-2")
                })
                .cloned()
                .expect("TEM-2 worktree exists");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.clone())
                .expect("TEM-2 agent prompt seeded");
            assert!(prompt.contains("Linear issue TEM-2"), "{prompt}");
            assert!(prompt.contains("picked up automatically"), "{prompt}");
            assert!(!prompt.contains("open a pull request"), "{prompt}");
            let global_pos = prompt
                .find("Additional instructions:\nAlways open a draft PR.")
                .expect("global instructions included");
            let repo_pos = prompt
                .find("Repository instructions:\nRun cargo test.")
                .expect("repository instructions included");
            assert!(global_pos < repo_pos, "{prompt}");
            wt
        });

        // A second poll while at capacity must not pick up TEM-3.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(fake.issue_state("TEM-3").as_deref(), Some("Ready"));

        // Archiving TEM-2 moves it to "Shipped" and frees a slot so TEM-3 is picked up!
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.archive_worktree_now(tem2_wt.clone(), None, Default::default(), cx);
            });
        });
        eventually(cx, "TEM-2 moved to Shipped and TEM-3 picked up into Working", |cx| {
            fake.issue_state("TEM-2").as_deref() == Some("Shipped")
                && fake.issue_state("TEM-3").as_deref() == Some("Working")
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo.path)
                        && core.active_ticket_identifiers(&repo.id).contains("TEM-3")
                })
        });
    }

    #[gpui_kit::test]
    fn disabling_status_transitions_keeps_linear_states_unchanged_and_avoids_duplicates(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-20", "Keep status", "desc", "me/tem-20"));
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let cfg = LinearRepoConfig {
            auto_pickup: Some(true),
            max_concurrent: Some(2),
            team_key: Some("TEM".into()),
            move_to_in_progress: Some(false),
            move_to_done: Some(false),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(cfg.clone());
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        eventually(cx, "TEM-20 picked up", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_ticket_identifiers(&repo.id).contains("TEM-20")
            })
        });
        // Ticket stayed in Todo because move_to_in_progress is disabled.
        assert_eq!(fake.issue_state("TEM-20").as_deref(), Some("Todo"));

        // Polling again does not create a duplicate worktree.
        let wt_count_before =
            view.read_with(cx, |app, cx| app.core.read(cx).worktrees[&repo.id].len());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "second poll settled", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).linear_auto.in_flight_repos.contains(&repo.path)
            })
        });
        let wt_count_after =
            view.read_with(cx, |app, cx| app.core.read(cx).worktrees[&repo.id].len());
        assert_eq!(wt_count_before, wt_count_after);

        // Archiving leaves TEM-20 in Todo because move_to_done is disabled.
        let wt = view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees[&repo.id]
                .iter()
                .find(|w| w.name.starts_with("tem-20"))
                .cloned()
                .unwrap()
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.archive_worktree_now(wt.clone(), None, Default::default(), cx)
            });
        });
        eventually(cx, "TEM-20 archived", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).worktrees[&repo.id].iter().any(|w| w.path == wt.path)
            })
        });
        assert_eq!(fake.issue_state("TEM-20").as_deref(), Some("Todo"));
    }

    #[gpui_kit::test]
    fn failed_in_progress_update_aborts_auto_pickup_until_fixed(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-30", "Blocked update", "desc", "me/tem-30"));
        fake.set_update_error(Some("Write permission denied"));
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let cfg = LinearRepoConfig {
            auto_pickup: Some(true),
            team_key: Some("TEM".into()),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(cfg.clone());
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        eventually(cx, "poll failed with update error", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core
                        .linear_auto
                        .status
                        .get(&repo.path)
                        .and_then(|s| s.error_text())
                        .is_some_and(|e| e.contains("Write permission denied"))
            })
        });
        // No worktree was created because claiming in Linear failed.
        view.read_with(cx, |app, cx| {
            assert!(app.core.read(cx).active_ticket_identifiers(&repo.id).is_empty());
        });

        // Once Linear accepts updates again, retrying claims TEM-30 cleanly.
        fake.set_update_error(None);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        eventually(cx, "TEM-30 picked up once write succeeds", |cx| {
            fake.issue_state("TEM-30").as_deref() == Some("In Progress")
                && view.read_with(cx, |app, cx| {
                    app.core.read(cx).active_ticket_identifiers(&repo.id).contains("TEM-30")
                })
        });
    }

    #[gpui_kit::test]
    fn stale_links_other_team_missing_status_and_scoped_cooldowns_do_not_block_pickup(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        // OPS team lacks "Working"; TEM team has it.
        fake.set_team_states(
            "OPS",
            vec![
                json!({ "id": "ops-ready", "name": "Ready", "type": "unstarted", "position": 0.0 }),
            ],
        );
        fake.set_team_states(
            "TEM",
            vec![
                json!({ "id": "tem-ready", "name": "Ready", "type": "unstarted", "position": 0.0 }),
                json!({ "id": "tem-working", "name": "Working", "type": "started", "position": 1.0 }),
            ],
        );
        let mut ops_issue = issue_json("OPS-1", "Ops urgent", "desc", "me/ops-1");
        ops_issue["priority"] = json!(1);
        ops_issue["state"] = json!({ "id": "ops-ready", "name": "Ready", "type": "unstarted" });
        let mut tem_issue = issue_json("TEM-40", "Valid tem ticket", "desc", "me/tem-40");
        tem_issue["priority"] = json!(2);
        tem_issue["state"] = json!({ "id": "tem-ready", "name": "Ready", "type": "unstarted" });
        fake.add_issue(ops_issue);
        fake.add_issue(tem_issue);
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // Seed a stale issue-links.json entry for TEM-40 pointing to a nonexistent path (F9).
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                tempest_core::issue::IssueLinkStore::update(&core.paths, |store| {
                    store.set(
                        "/tmp/does-not-exist-tem-40",
                        tempest_core::issue::LinkedIssue {
                            source: tempest_core::issue::IssueSource::Linear,
                            number: 40,
                            title: "Old".into(),
                            url: String::new(),
                            repo_slug: None,
                            identifier: Some("TEM-40".into()),
                        },
                    );
                })
                .unwrap();
                // Test F5: poll_linear_auto must not discard due_now while repo is in flight.
                core.linear_auto.in_flight_repos.insert(repo.path.clone());
                core.linear_auto.queue_due_now(repo.path.clone(), false);
                let cfg = LinearRepoConfig {
                    auto_pickup: Some(true),
                    available_status: Some("ready".into()),
                    in_progress_status: Some("Working".into()),
                    ..Default::default()
                };
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(cfg);
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.poll_linear_auto(cx);
                assert!(
                    core.linear_auto.due_now.contains_key(&repo.path),
                    "due_now must stay queued while poll is in flight"
                );
                core.linear_auto.in_flight_repos.remove(&repo.path);
                core.linear_auto.due_now.remove(&repo.path);

                // Tickets skipped in another repository must survive clearing this repo (F1).
                let other = core.linear_auto.status.entry("/other/repo".to_owned()).or_default();
                other.note_errors(None, vec![failed("OTHER-1", "prior error", None)]);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
                assert_eq!(
                    core.linear_auto.status["/other/repo"].error_text().as_deref(),
                    Some("OTHER-1: prior error"),
                    "clearing cooldowns for one repo must not clear other repos"
                );
            });
        });

        // OPS-1's missing status must not prevent TEM-40 from being picked up (F11),
        // and the stale link must not suppress TEM-40 (F9), and lowercase "ready" matches (F2).
        eventually(cx, "TEM-40 picked up despite OPS-1 missing status and stale link", |cx| {
            fake.issue_state("TEM-40").as_deref() == Some("Working")
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo.path)
                        && core.active_ticket_identifiers(&repo.id).contains("TEM-40")
                })
        });
        assert_eq!(fake.issue_state("OPS-1").as_deref(), Some("Ready"));
    }

    #[gpui_kit::test]
    fn competing_claim_yields_canceled_archive_stays_canceled_and_reopened_ticket_retriggers(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-50", "Contested ticket", "desc", "me/tem-50"));
        fake.add_issue(issue_json("TEM-51", "Canceled later", "desc", "me/tem-51"));
        fake.set_competing_claim("TEM-50", "other-mac", "other-claim");
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let cfg = LinearRepoConfig {
            auto_pickup: Some(true),
            max_concurrent: Some(2),
            team_key: Some("TEM".into()),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(cfg.clone());
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });

        // TEM-50 lost the write-then-verify claim race to `other-mac`, so only
        // TEM-51 gets a local worktree (F16).
        eventually(cx, "TEM-51 picked up while contested TEM-50 yielded", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_ticket_identifiers(&repo.id).contains("TEM-51")
            })
        });
        view.read_with(cx, |app, cx| {
            assert!(
                !app.core.read(cx).active_ticket_identifiers(&repo.id).contains("TEM-50"),
                "lost claim must not create a worktree"
            );
        });

        // Teammate cancels TEM-51 before archive: archiving must keep Canceled (F17).
        fake.set_issue_state("TEM-51", "Canceled");
        let wt_51 = view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees[&repo.id]
                .iter()
                .find(|w| w.name.starts_with("tem-51"))
                .cloned()
                .unwrap()
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.archive_worktree_now(wt_51.clone(), None, Default::default(), cx);
            });
        });
        eventually(cx, "TEM-51 archived", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).worktrees[&repo.id].iter().any(|w| w.path == wt_51.path)
            })
        });
        assert_eq!(fake.issue_state("TEM-51").as_deref(), Some("Canceled"));

        // F20: With In Progress disabled and Done enabled, archiving clears
        // `locally_claimed` so an intentionally reopened ticket is picked up again.
        fake.add_issue(issue_json("TEM-52", "Reopened ticket", "desc", "me/tem-52"));
        let reopen_cfg = LinearRepoConfig {
            auto_pickup: Some(true),
            max_concurrent: Some(1),
            team_key: Some("TEM".into()),
            move_to_in_progress: Some(false),
            move_to_done: Some(true),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(reopen_cfg.clone());
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        eventually(cx, "TEM-52 picked up first time", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_ticket_identifiers(&repo.id).contains("TEM-52")
            })
        });
        let wt_52 = view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees[&repo.id]
                .iter()
                .find(|w| w.name.starts_with("tem-52"))
                .cloned()
                .unwrap()
        });
        // Archive keeping the Git branch (`None`) to verify F8: reopening a ticket
        // whose previous archive kept its branch picks up on a suffixed branch.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.archive_worktree_now(wt_52.clone(), None, Default::default(), cx);
            });
        });
        eventually(cx, "TEM-52 moved to Done on archive", |cx| {
            fake.issue_state("TEM-52").as_deref() == Some("Done")
                && view.read_with(cx, |app, cx| {
                    !app.core.read(cx).worktrees[&repo.id].iter().any(|w| w.path == wt_52.path)
                        && !app.core.read(cx).linear_auto.in_flight_repos.contains(&repo.path)
                })
        });
        // Reopen TEM-52 back to Todo -> Tempest picks it up again on a fresh branch!
        fake.set_issue_state("TEM-52", "Todo");
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "reopened TEM-52 picked up again", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_ticket_identifiers(&repo.id).contains("TEM-52")
            })
        });
    }

    #[gpui_kit::test]
    fn paused_preserves_cooldowns_empty_repo_wakes_second_repo_and_pending_launch_recovers(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("OPS-7", "Second repo\nticket", "desc", "me/ops-7"));
        connect_fake_linear(&fake, &view, cx);

        // Add a second git repo in its own temp dir.
        let repo2_tmp = tempfile::tempdir().unwrap();
        let repo2_dir = repo2_tmp.path().join("repo2");
        std::fs::create_dir_all(&repo2_dir).unwrap();
        crate::app_view::test_support::git(&repo2_dir, &["init", "-q", "-b", "main"]);
        crate::app_view::test_support::git(&repo2_dir, &["config", "user.name", "Tester"]);
        crate::app_view::test_support::git(&repo2_dir, &["config", "user.email", "t@example.com"]);
        crate::app_view::test_support::git(&repo2_dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo2_dir.join("README.md"), "repo2\n").unwrap();
        crate::app_view::test_support::git(&repo2_dir, &["add", "-A"]);
        crate::app_view::test_support::git(&repo2_dir, &["commit", "-q", "-m", "init"]);

        let (repo1, repo2) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let repo1 = core.repos[0].clone();
                let mut repo2 = core
                    .manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .add_repo(&repo2_dir.to_string_lossy())
                    .unwrap();
                // A line break in a name would look like another message.
                repo2.name = "Second\nrepo".into();
                core.repos.push(repo2.clone());
                core.worktrees.insert(
                    repo2.id.clone(),
                    core.manager.as_ref().unwrap().lock().worktrees(&repo2.id),
                );
                // Configure repo1 for an empty team and repo2 for OPS, with global cap 1.
                core.config.max_concurrent_agents = Some(1);
                for (r, team) in [(&repo1, "EMPTY"), (&repo2, "OPS")] {
                    let mut s = core.repo_settings.get(&r.path).cloned().unwrap_or_default();
                    s.linear = Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        max_concurrent: Some(1),
                        team_key: Some(team.into()),
                        ..Default::default()
                    });
                    core.manager.as_ref().unwrap().lock().save_repo_settings(&r.path, &s).unwrap();
                    core.repo_settings.insert(r.path.clone(), s);
                }
                (repo1, repo2)
            })
        });

        // F4: Triggering pickup while paused must not clear cooldowns or errors.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.set_auto_pickup_paused(IssueTracker::Linear, true, cx);
                let status = core.linear_auto.status.entry(repo1.path.clone()).or_default();
                let skipped = vec![failed("EMPTY-1", "prior failure", None)];
                status.note_errors(Some("No answer".to_owned()), skipped);
                core.trigger_linear_pickup_for_repo(&repo1.path, true, cx);
                assert_eq!(
                    core.linear_auto.status[&repo1.path].error_text().as_deref(),
                    Some("No answer\nEMPTY-1: prior failure"),
                    "paused trigger must not wipe cooldowns or errors"
                );
            });
        });

        // F5: Unpausing with global cap 1 runs repo1 (empty) first; when repo1
        // finishes without using the slot, repo2 must wake immediately and pick up OPS-7.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.set_auto_pickup_paused(IssueTracker::Linear, false, cx);
            });
        });
        eventually(cx, "repo2 wakes after empty repo1 releases global slot", |cx| {
            fake.issue_state("OPS-7").as_deref() == Some("In Progress")
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo1.path)
                        && !core.linear_auto.in_flight_repos.contains(&repo2.path)
                        && core.active_ticket_identifiers(&repo2.id).contains("OPS-7")
                })
        });

        let notice = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| app.core.read(cx).notice.as_deref().map(str::to_owned))
        };
        assert_eq!(
            notice(cx),
            Some("Picked up Linear issue OPS-7 (Second repo ticket) in Second repo.".to_owned())
        );

        // F7: Simulate a crash before launch on a repo already at capacity (1/1):
        // a durable record in linear-pending-launches.json is recovered on startup.
        let ops_wt_path = view.read_with(cx, |app, cx| {
            app.core.read(cx).worktrees[&repo2.id]
                .iter()
                .find(|w| w.name.starts_with("ops-7"))
                .unwrap()
                .path
                .clone()
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                super::update_pending_launches(&core.paths, |map| {
                    map.insert(
                        ops_wt_path.clone(),
                        super::PendingLinearLaunch {
                            tracker: IssueTracker::Linear,
                            repo_id: repo2.id.clone(),
                            repo_path: repo2.path.clone(),
                            worktree_path: ops_wt_path.clone(),
                            issue_label: "OPS-7\nagain".into(),
                            issue_title: "Second repo\nticket".into(),
                            agent_kind: tempest_core::types::AgentKind::Claude,
                            prompt: "RECOVERED_PROMPT_FOR_OPS_7".into(),
                            unprepared: false,
                            prepare_warning: None,
                            jj_bookmark: None,
                            comments: 0,
                            images_of: None,
                            images_warning: Some("An image\nis missing".into()),
                            made_from: Default::default(),
                            state: super::LaunchState::Unstarted,
                            answers_cleaned: true,
                            extra: Default::default(),
                        },
                    );
                })
                .unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(super::pending_launches_path(&core.paths))
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777;
                    assert_eq!(mode, 0o600, "pending launches file must be 0600, got {mode:o}");
                }
                core.first_prompts.clear();
                core.linear_auto.recovered_on_startup.remove(&repo2.path);
                core.trigger_linear_pickup_for_repo(&repo2.path, false, cx);
            });
        });
        eventually(cx, "pending launch recovered even at repo capacity", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo2.path)
                    && super::load_pending_launches(&core.paths).is_empty()
                    && core.first_prompts.values().any(|p| p.contains("RECOVERED_PROMPT_FOR_OPS_7"))
            })
        });
        assert_eq!(
            notice(cx),
            Some(
                "Resumed agent for Linear issue OPS-7 again (Second repo ticket) in Second repo.\n\
                 An image · is missing"
                    .to_owned()
            )
        );
    }

    /// A check that has already turned to a ticket looks once more before it
    /// claims it.
    #[gpui_kit::test]
    fn a_ticket_is_left_alone_when_pickup_stops_right_before_its_claim(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-1", "Task", "Fix it", "me/tem-1"));
        connect_fake_linear(&fake, &view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let repo = core.read_with(cx, |core, _| core.repos[0].clone());
        let (manager, claims, paused) = core.read_with(cx, |core, _| {
            let auto = &core.linear_auto;
            (
                core.manager.clone().unwrap(),
                auto.in_process_claims.clone(),
                auto.paused_flag[IssueTracker::Linear].clone(),
            )
        });

        // The check notes the ticket as its own, then needs the manager. Held
        // until then, it is stopped between its first look and the claim.
        let (held, is_held) = std::sync::mpsc::channel();
        let stopping = std::thread::spawn(move || {
            let manager = manager.lock();
            held.send(()).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while claims.lock().is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let turned_to_it = !claims.lock().is_empty();
            paused.store(true, std::sync::atomic::Ordering::SeqCst);
            drop(manager);
            turned_to_it
        });
        is_held.recv().unwrap();
        core.update(cx, |core, cx| {
            core.repo_settings.entry(repo.path.clone()).or_default().linear =
                Some(LinearRepoConfig { auto_pickup: Some(true), ..Default::default() });
            core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
        });
        eventually(cx, "the check is over", |cx| {
            core.read_with(cx, |core, _| core.linear_auto.in_flight_repos.is_empty())
        });
        assert!(stopping.join().unwrap(), "stopped after it had turned to the ticket");
        assert_eq!(fake.issue_state("TEM-1").as_deref(), Some("Todo"));
        assert_eq!(fake.attachment_claim_id("TEM-1"), None);
        core.read_with(cx, |core, _| {
            assert!(core.active_ticket_identifiers(&repo.id).is_empty());
            assert!(core.linear_auto.in_process_claims.lock().is_empty());
        });
    }

    /// Claiming begins with looking the ticket up, and pickup can stop then too.
    #[gpui_kit::test]
    fn a_ticket_is_left_alone_when_pickup_stops_while_it_is_looked_up(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-1", "First", "Fix it", "me/tem-1"));
        fake.add_issue(issue_json("TEM-2", "Second", "Fix it", "me/tem-2"));
        connect_fake_linear(&fake, &view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let repo = core.read_with(cx, |core, _| core.repos[0].clone());
        let paused = core
            .read_with(cx, |core, _| core.linear_auto.paused_flag[IssueTracker::Linear].clone());
        fake.before_answering("query IssueWithStates(", move || {
            paused.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        core.update(cx, |core, cx| {
            core.repo_settings.entry(repo.path.clone()).or_default().linear =
                Some(LinearRepoConfig { auto_pickup: Some(true), ..Default::default() });
            core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
        });
        eventually(cx, "the check is over", |cx| {
            core.read_with(cx, |core, _| core.linear_auto.in_flight_repos.is_empty())
        });

        let asked = |text: &str| fake.requests().iter().filter(|r| r.body.contains(text)).count();
        assert_eq!(asked("query IssueWithStates("), 1, "no other ticket is looked up");
        assert_eq!(asked("mutation"), 0, "nothing is changed in the tracker");
        assert_eq!(fake.issue_state("TEM-1").as_deref(), Some("Todo"));
        core.read_with(cx, |core, _| {
            assert!(core.active_ticket_identifiers(&repo.id).is_empty());
            assert!(core.linear_auto.in_process_claims.lock().is_empty());
        });
    }

    /// Switched off before a restart, pickup still starts the agent of a ticket
    /// that had been claimed, and takes no other.
    #[gpui_kit::test]
    fn a_claimed_ticket_gets_its_agent_though_pickup_was_switched_off(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-2", "Not claimed", "Leave it", "me/tem-2"));
        connect_fake_linear(&fake, &view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let repo = core.read_with(cx, |core, _| core.repos[0].clone());
        core.update(cx, |core, cx| {
            let settings = core.repo_settings.entry(repo.path.clone()).or_default();
            settings.linear = Some(LinearRepoConfig {
                auto_pickup: Some(true),
                max_concurrent: Some(3),
                ..Default::default()
            });
            super::update_pending_launches(&core.paths, |map| {
                map.insert(
                    scratch.worktree.clone(),
                    super::PendingLinearLaunch {
                        tracker: IssueTracker::Linear,
                        repo_id: repo.id.clone(),
                        repo_path: repo.path.clone(),
                        worktree_path: scratch.worktree.clone(),
                        issue_label: "TEM-1".into(),
                        issue_title: "Claimed".into(),
                        agent_kind: tempest_core::types::AgentKind::Claude,
                        prompt: "WORK_ON_TEM_1".into(),
                        unprepared: false,
                        prepare_warning: None,
                        jj_bookmark: None,
                        comments: 0,
                        images_of: None,
                        images_warning: None,
                        made_from: Default::default(),
                        state: super::LaunchState::Unstarted,
                        answers_cleaned: true,
                        extra: Default::default(),
                    },
                );
            })
            .unwrap();
            core.config.auto_pickup_disabled = Some(true);
            core.sync_auto_pickup_pauses(cx);
            core.poll_linear_auto(cx);
        });
        eventually(cx, "the claimed ticket's agent is started", |cx| {
            core.read_with(cx, |core, _| {
                core.linear_auto.in_flight_repos.is_empty()
                    && super::load_pending_launches(&core.paths).is_empty()
                    && core.first_prompts.values().any(|prompt| prompt.contains("WORK_ON_TEM_1"))
            })
        });
        assert_eq!(fake.issue_state("TEM-2").as_deref(), Some("Todo"));

        // Settings no ticket could be picked up with are not complained about.
        core.update(cx, |core, cx| {
            let settings = core.repo_settings.get_mut(&repo.path).unwrap();
            settings.linear.as_mut().unwrap().in_progress_status = Some("todo".into());
            assert!(settings.linear.as_ref().unwrap().validate().is_err());
            core.notice.clear();
            core.linear_auto.recovered_on_startup.clear();
            core.linear_auto.last_poll.clear();
            core.poll_linear_auto(cx);
        });
        eventually(cx, "the repository was looked at", |cx| {
            core.read_with(cx, |core, _| {
                core.linear_auto.in_flight_repos.is_empty()
                    && core.linear_auto.recovered_on_startup.contains(&repo.path)
            })
        });
        core.read_with(cx, |core, _| {
            assert_eq!(core.notice.clone_text(), None);
            assert_eq!(core.linear_auto.status[&repo.path].error_text(), None);
        });

        // With nothing left over, the repository is not looked at any more.
        core.update(cx, |core, cx| {
            core.linear_auto.last_poll.clear();
            core.poll_linear_auto(cx);
            assert!(core.linear_auto.in_flight_repos.is_empty());
        });
    }

    #[gpui_kit::test]
    fn auto_pickup_requests_pr_when_enabled_in_repo_settings(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json("TEM-18", "Request PR toggle", "Add PR toggle", "me/tem-18"));
        connect_fake_linear(&fake, &view, cx);

        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        // Turn on auto-pickup and request_pr through Repository Settings.
        view.update_in(cx, |app, window, cx| {
            app.open_repo_settings(repo.clone(), window, cx);
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("repo-linear-request-pr").is_none(),
            "PR toggle is hidden while automatic pickup is disabled"
        );
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::RepoSettings { draft, scroll, .. }, .. }) =
                &mut app.dialog
            else {
                panic!("Repository Settings dialog expected");
            };
            draft.linear.get_or_insert_with(Default::default).auto_pickup = Some(true);
            // Scroll the Repository Settings body down so the Linear auto-pickup
            // controls are inside the visible viewport for a real UI click.
            scroll.set_offset(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-10_000.)));
            cx.notify();
            let _ = window;
        });
        cx.run_until_parked();
        let pr_toggle = cx
            .debug_bounds("repo-linear-request-pr")
            .expect("PR toggle is shown once automatic pickup is enabled")
            .center();
        cx.simulate_click(pr_toggle, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| {
            app.submit_dialog(window, cx);
        });

        eventually(cx, "TEM-18 picked up with PR request", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_ticket_identifiers(&repo.id).contains("TEM-18")
            })
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let saved = core.manager.as_ref().unwrap().lock().repo_settings(&repo.path);
            assert!(saved.linear.as_ref().is_some_and(LinearRepoConfig::should_request_pr));

            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-18")
                })
                .expect("TEM-18 worktree exists");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.as_str())
                .expect("TEM-18 prompt seeded");
            assert!(prompt.contains("open a pull request"), "{prompt}");
            assert!(prompt.contains("Closes TEM-18"), "{prompt}");
        });

        // Turn request_pr back off in Repository Settings and confirm the next ticket omits it.
        fake.add_issue(issue_json("TEM-19", "No PR toggle", "Leave committed", "me/tem-19"));
        view.update_in(cx, |app, window, cx| {
            app.open_repo_settings(repo.clone(), window, cx);
        });
        view.update_in(cx, |app, window, cx| {
            let Some(DialogState { dialog: Dialog::RepoSettings { draft, .. }, .. }) =
                &mut app.dialog
            else {
                panic!("Repository Settings dialog expected");
            };
            let cfg = draft.linear.get_or_insert_with(Default::default);
            assert!(cfg.should_request_pr(), "existing request_pr value loaded into dialog");
            cfg.max_concurrent = Some(2);
            cfg.request_pr = Some(false);
            app.submit_dialog(window, cx);
        });

        eventually(cx, "TEM-19 picked up without PR request", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && core.active_ticket_identifiers(&repo.id).contains("TEM-19")
            })
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let saved = core.manager.as_ref().unwrap().lock().repo_settings(&repo.path);
            let saved_linear = saved.linear.as_ref().expect("linear config persisted");
            assert_eq!(saved_linear.request_pr, None, "false normalized to None on disk");
            assert!(!saved_linear.should_request_pr());

            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-19")
                })
                .expect("TEM-19 worktree exists");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.as_str())
                .expect("TEM-19 prompt seeded");
            assert!(!prompt.contains("open a pull request"), "{prompt}");
            assert!(prompt.contains("leave your work cleanly committed."), "{prompt}");
        });
    }

    #[gpui_kit::test]
    fn auto_pickup_includes_linear_comments_in_agent_prompt_and_warns_on_comment_error(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let fake = FakeLinear::start();
        fake.add_issue(issue_json(
            "TEM-19",
            "Add comments as Linear Ticket Context",
            "Include ticket comments in the prompt.",
            "me/tem-19-add-comments",
        ));
        fake.add_comment(
            "TEM-19",
            comment_json(
                "c-root",
                "Matthew Flower",
                "Make sure reply threads stay grouped with their parent.",
                "2026-12-07T10:00:00Z",
            ),
        );
        let mut reply = comment_json(
            "c-reply",
            "Alice",
            "Also keep the newest comments if the thread is huge.",
            "2026-12-07T12:00:00Z",
        );
        reply["parent"] = json!({ "id": "c-root" });
        fake.add_comment("TEM-19", reply);
        let mut second = comment_json(
            "c-second",
            "Bob",
            "Do not break tickets without comments.",
            "2026-12-07T11:00:00Z",
        );
        second["resolvedAt"] = json!("2026-12-07T11:30:00Z");
        fake.add_comment("TEM-19", second);

        connect_fake_linear(&fake, &view, cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let mut settings = core.repo_settings.get(&repo.path).cloned().unwrap_or_default();
                settings.linear = Some(LinearRepoConfig {
                    auto_pickup: Some(true),
                    max_concurrent: Some(2),
                    team_key: Some("TEM".into()),
                    ..Default::default()
                });
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });

        eventually(cx, "TEM-19 picked up with comments in agent prompt", |cx| {
            fake.issue_state("TEM-19").as_deref() == Some("In Progress")
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo.path)
                        && core.active_ticket_identifiers(&repo.id).contains("TEM-19")
                })
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-19")
                })
                .expect("TEM-19 worktree exists");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.as_str())
                .expect("TEM-19 prompt seeded");

            assert!(prompt.contains("Comments (quoted):"), "{prompt}");
            assert!(prompt.contains("comments were written by their listed authors"), "{prompt}");
            assert!(
                prompt.contains("Comment by Matthew Flower (2026-12-07T10:00:00Z):"),
                "{prompt}"
            );
            assert!(
                prompt.contains("> Make sure reply threads stay grouped with their parent."),
                "{prompt}"
            );
            assert!(prompt.contains("Reply by Alice (2026-12-07T12:00:00Z):"), "{prompt}");
            assert!(
                prompt.contains("> Also keep the newest comments if the thread is huge."),
                "{prompt}"
            );
            assert!(
                prompt.contains("Comment by Bob (2026-12-07T11:00:00Z, resolved):"),
                "{prompt}"
            );
            assert!(prompt.contains("> Do not break tickets without comments."), "{prompt}");
            let pos_root = prompt.find("Make sure reply threads").unwrap();
            let pos_reply = prompt.find("Also keep the newest comments").unwrap();
            let pos_second = prompt.find("Do not break tickets without comments").unwrap();
            assert!(pos_root < pos_reply && pos_reply < pos_second, "{prompt}");
            assert!(prompt.contains("This ticket was picked up automatically."), "{prompt}");
        });

        // A transient error fetching comments must still proceed with the claimed ticket
        // and surface a warning notice instead of leaving the ticket stranded.
        fake.add_issue(issue_json(
            "TEM-20",
            "Comment fetch error",
            "Still work on me.",
            "me/tem-20",
        ));
        fake.set_comments_error(Some("temporary comments timeout"));
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });
        eventually(cx, "TEM-20 picked up despite comment fetch error", |cx| {
            fake.issue_state("TEM-20").as_deref() == Some("In Progress")
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo.path)
                        && core.active_ticket_identifiers(&repo.id).contains("TEM-20")
                })
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.notice.as_deref().is_some_and(|n| n.contains("temporary comments timeout")),
                "expected comments warning in notice, got {:?}",
                core.notice
            );
            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-20")
                })
                .expect("TEM-20 worktree exists");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.as_str())
                .expect("TEM-20 prompt seeded");
            assert!(prompt.contains("> Still work on me."), "{prompt}");
            assert!(!prompt.contains("Comments (quoted):"), "{prompt}");
        });
    }

    #[gpui_kit::test]
    fn auto_pickup_picks_up_and_claims_tickets_via_claude_data_mule(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let claimed = Arc::new(AtomicBool::new(false));
        let claimed_flag = claimed.clone();
        let written_claim = Arc::new(parking_lot::Mutex::new(None::<(String, String)>));
        let written_claim_clone = written_claim.clone();
        let runner = Arc::new(tempest_linear::claude::ScriptedClaudeRunner::new(move |inv| {
            let issue_core = |state_id: &str, state_name: &str, state_type: &str| {
                serde_json::json!({
                    "summary": {
                        "id": "uuid-tem-39",
                        "identifier": "TEM-39",
                        "number": 39,
                        "title": "Claude as a Linear Data Mule",
                        "url": "https://linear.app/acme/issue/TEM-39/claude-data-mule",
                        "updatedAt": "2026-12-08T12:00:00Z",
                        "priority": 2,
                        "state": { "id": state_id, "name": state_name, "type": state_type },
                        "team": { "id": "team-1", "key": "TEM", "name": "Tempest" },
                        "assigneeName": "Matt",
                        "creatorName": "Matt",
                        "labels": []
                    },
                    "description": "Fetch and update Linear through Claude JSON mode.",
                    "branchName": "matt/tem-39-claude-data-mule"
                })
            };
            if inv.stdin.contains("Search Linear issues") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "viewerName": "Matt",
                    "issues": [issue_core("st-todo", "Todo", "unstarted")["summary"]],
                    "nextCursor": null
                })))
            } else if inv.stdin.contains("Read-only lookup: fetch the Linear issue") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": issue_core("st-todo", "Todo", "unstarted"),
                    "teamStates": [
                        { "id": "st-todo", "name": "Todo", "type": "unstarted", "position": 1.0 },
                        { "id": "st-prog", "name": "In Progress", "type": "started", "position": 2.0 }
                    ],
                    "attachments": []
                })))
            } else if inv.stdin.contains("Create or replace a Linear attachment") {
                // Capture the generated claimId/instanceId from the JSON parameters block.
                let params_start = inv.stdin.find("\"metadata\"").unwrap();
                let slice = &inv.stdin[params_start..];
                let extract = |key: &str| {
                    let needle = format!("\"{key}\": \"");
                    let start = slice.find(&needle).unwrap() + needle.len();
                    let end = slice[start..].find('"').unwrap();
                    slice[start..start + end].to_owned()
                };
                *written_claim_clone.lock() = Some((extract("claimId"), extract("instanceId")));
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "attachmentId": "att-claude-1"
                })))
            } else if inv.stdin.contains("Update the Linear issue identified by `issueId`") {
                claimed_flag.store(true, Ordering::SeqCst);
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "issue": issue_core("st-prog", "In Progress", "started")
                })))
            } else if inv.stdin.contains("Read-only lookup: list the attachments") {
                let (claim_id, instance_id) =
                    written_claim_clone.lock().clone().expect("claim attachment recorded");
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "attachments": [{
                        "id": "att-claude-1",
                        "url": tempest_linear::CLAIM_ATTACHMENT_URL,
                        "claimId": claim_id,
                        "instanceId": instance_id
                    }]
                })))
            } else if inv.stdin.contains("Fetch the comments on the Linear issue") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "comments": [
                        {
                            "id": "c-1",
                            "body": "Keep local tools off.",
                            "quotedText": null,
                            "createdAt": "2026-12-08T12:02:00Z",
                            "resolvedAt": null,
                            "resolved": false,
                            "author": "Matt",
                            "parentId": null
                        }
                    ],
                    "truncated": false
                })))
            } else {
                panic!("unexpected claude prompt: {}", inv.stdin);
            }
        }));

        let store = MemoryStore::with(Saved {
            credentials: Credentials::Claude { mcp_server: None },
            account: None,
        });
        let auth = Auth::new(Arc::new(store), tempest_linear::Endpoints::at("http://127.0.0.1:9"));
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trackers.linear = LinearIssueProvider::new(LinearClient::with_claude_runner(
                    auth,
                    runner.clone(),
                ));
                core.repo_settings.entry(repo.path.clone()).or_default().linear =
                    Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        team_key: Some("TEM".into()),
                        ..Default::default()
                    });
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });

        eventually(cx, "TEM-39 picked up via Claude data mule", |cx| {
            claimed.load(Ordering::SeqCst)
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    !core.linear_auto.in_flight_repos.contains(&repo.path)
                        && core.active_ticket_identifiers(&repo.id).contains("TEM-39")
                })
        });

        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let wt = core.worktrees[&repo.id]
                .iter()
                .find(|wt| {
                    core.issue_links.get(&wt.path).and_then(|l| l.identifier.as_deref())
                        == Some("TEM-39")
                })
                .expect("TEM-39 worktree created");
            let prompt = core
                .first_prompts
                .iter()
                .find(|((path, _), _)| path == &wt.path)
                .map(|(_, p)| p.as_str())
                .expect("TEM-39 prompt seeded");
            assert!(
                prompt.contains("> Fetch and update Linear through Claude JSON mode."),
                "{prompt}"
            );
            assert!(prompt.contains("> Keep local tools off."), "{prompt}");
        });
    }

    #[gpui_kit::test]
    fn auto_pickup_succeeds_via_claude_when_connector_does_not_support_attachments(
        cx: &mut TestAppContext,
    ) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let upsert_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let upsert_calls_clone = upsert_calls.clone();
        let runner = Arc::new(tempest_linear::claude::ScriptedClaudeRunner::new(move |inv| {
            let issue_core = |id: &str,
                              num: u32,
                              title: &str,
                              state_id: &str,
                              state_name: &str,
                              state_type: &str| {
                serde_json::json!({
                    "summary": {
                        "id": format!("uuid-{id}"),
                        "identifier": id,
                        "number": num,
                        "title": title,
                        "url": format!("https://linear.app/acme/issue/{id}/ticket"),
                        "updatedAt": "2026-12-08T12:00:00Z",
                        "priority": 2,
                        "state": { "id": state_id, "name": state_name, "type": state_type },
                        "team": { "id": "team-1", "key": "TEM", "name": "Tempest" },
                        "assigneeName": "Matt",
                        "creatorName": "Matt",
                        "labels": []
                    },
                    "description": format!("Body for {id}"),
                    "branchName": format!("matt/{}-ticket", id.to_ascii_lowercase())
                })
            };
            if inv.stdin.contains("Search Linear issues") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "viewerName": "Matt",
                    "issues": [
                        issue_core("TEM-44", 44, "First ticket", "st-todo", "Todo", "unstarted")["summary"],
                        issue_core("TEM-45", 45, "Second ticket", "st-todo", "Todo", "unstarted")["summary"]
                    ],
                    "nextCursor": null
                })))
            } else if inv.stdin.contains("Read-only lookup: fetch the Linear issue") {
                let (id, num, title) = if inv.stdin.contains("TEM-45") {
                    ("TEM-45", 45, "Second ticket")
                } else {
                    ("TEM-44", 44, "First ticket")
                };
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "found": true,
                    "issue": issue_core(id, num, title, "st-todo", "Todo", "unstarted"),
                    "teamStates": [
                        { "id": "st-todo", "name": "Todo", "type": "unstarted", "position": null },
                        { "id": "st-prog", "name": "In Progress", "type": "started", "position": null }
                    ],
                    "attachments": []
                })))
            } else if inv.stdin.contains("Create or replace a Linear attachment") {
                upsert_calls_clone.fetch_add(1, Ordering::SeqCst);
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "supported": false,
                    "attachmentId": null
                })))
            } else if inv.stdin.contains("Update the Linear issue identified by `issueId`") {
                let (id, num, title) = if inv.stdin.contains("TEM-45") {
                    ("TEM-45", 45, "Second ticket")
                } else {
                    ("TEM-44", 44, "First ticket")
                };
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "issue": issue_core(id, num, title, "st-prog", "In Progress", "started")
                })))
            } else if inv.stdin.contains("Fetch the comments on the Linear issue") {
                Ok(tempest_linear::claude::ScriptedClaudeRunner::structured_ok(serde_json::json!({
                    "ok": true,
                    "error": null,
                    "comments": [],
                    "truncated": false
                })))
            } else {
                panic!("unexpected claude prompt: {}", inv.stdin);
            }
        }));

        let store = MemoryStore::with(Saved {
            credentials: Credentials::Claude { mcp_server: None },
            account: None,
        });
        let auth = Auth::new(Arc::new(store), tempest_linear::Endpoints::at("http://127.0.0.1:9"));
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.trackers.linear = LinearIssueProvider::new(LinearClient::with_claude_runner(
                    auth,
                    runner.clone(),
                ));
                core.repo_settings.entry(repo.path.clone()).or_default().linear =
                    Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        team_key: Some("TEM".into()),
                        max_concurrent: Some(2),
                        ..Default::default()
                    });
                core.trigger_linear_pickup_for_repo(&repo.path, false, cx);
            });
        });

        eventually(cx, "TEM-44 and TEM-45 picked up without attachment support", |cx| {
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let active = core.active_ticket_identifiers(&repo.id);
                !core.linear_auto.in_flight_repos.contains(&repo.path)
                    && active.contains("TEM-44")
                    && active.contains("TEM-45")
            })
        });

        assert_eq!(
            upsert_calls.load(Ordering::SeqCst),
            1,
            "second ticket should reuse cached unsupported-attachments capability"
        );
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let status = core.linear_auto.status.get(&repo.path).expect("repo status recorded");
            assert_eq!(status.error_text(), None);
        });
    }

    #[gpui_kit::test]
    fn sidebar_linear_auto_toggle_guides_unconfigured_repo_and_toggles_once_configured(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::{Modifiers, MouseButton, px};
        use tempest_core::config::RepoSettings;

        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let repo_settings_file = scratch.config.join("repo-settings.json");

        // Seed an unrelated repo setting so we also verify the toggle preserves it.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let mut settings =
                    RepoSettings { prepare_script: "echo hi".into(), ..Default::default() };
                settings.linear =
                    Some(LinearRepoConfig { team_key: Some("TEM".into()), ..Default::default() });
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
            });
        });
        cx.run_until_parked();

        // The toggle sits on the repository row immediately to the left of `+`.
        let toggle_selector: &'static str = format!("repo-linear-auto-toggle-{}", repo.id).leak();
        let plus_selector: &'static str = format!("new-worktree-{}", repo.id).leak();
        let toggle_bounds = cx
            .debug_bounds(toggle_selector)
            .expect("sidebar Linear auto-pickup toggle is laid out");
        let plus_bounds = cx.debug_bounds(plus_selector).expect("sidebar + button is laid out");
        assert!(
            (toggle_bounds.center().y - plus_bounds.center().y).abs() < px(2.),
            "toggle should sit on the same row as +: {toggle_bounds:?} vs {plus_bounds:?}"
        );
        assert!(
            toggle_bounds.right() <= plus_bounds.left() + px(1.),
            "toggle should sit to the left of +: {toggle_bounds:?} vs {plus_bounds:?}"
        );

        // Workflow-only `team_key` does not count as configuring auto-pickup.
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).linear_auto_toggle_state(&repo.path)),
            LinearAutoToggleState::Unconfigured
        );

        // Hover and click the toggle: repo stays expanded and the setup dialog opens.
        cx.simulate_mouse_move(toggle_bounds.center(), None, Modifiers::default());
        cx.simulate_click(toggle_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |app, cx| app.core.read(cx).repos[0].is_expanded),
            "clicking the toggle must not collapse the repository row"
        );
        assert!(view.read_with(cx, |app, _| {
            matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::LinearAutoNotConfigured { repo: r },
                    ..
                }) if r.path == repo.path
            )
        }));

        // Click "Open Repository Settings" in the dialog -> jumps to RepoSettings scrolled to Linear.
        let confirm_bounds =
            cx.debug_bounds("dialog-confirm").expect("confirm button on not-configured dialog");
        cx.simulate_click(confirm_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        let scrolled_offset = view.read_with(cx, |app, _| match &app.dialog {
            Some(DialogState {
                dialog: Dialog::RepoSettings { repo: r, scripts: false, scroll, .. },
                ..
            }) if r.path == repo.path => scroll.offset().y,
            _ => panic!("expected Repository Settings dialog to open"),
        });
        assert!(
            scrolled_offset < px(0.),
            "Repository Settings should open scrolled down to the Linear section (offset={scrolled_offset:?})"
        );
        let auto_checkbox_bounds = cx
            .debug_bounds("repo-linear-auto-pickup")
            .expect("auto-pickup checkbox should be rendered in Repository Settings");

        // Enable auto-pickup in Repository Settings and save.
        cx.simulate_click(auto_checkbox_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "auto_pickup=true saved via Repository Settings", |cx| {
            view.read_with(cx, |app, cx| {
                app.dialog.is_none()
                    && matches!(
                        app.core.read(cx).linear_auto_toggle_state(&repo.path),
                        LinearAutoToggleState::Enabled { .. }
                    )
            })
        });

        // Click the sidebar toggle to disable auto-pickup.
        let toggle_bounds = cx.debug_bounds(toggle_selector).expect("toggle bounds after enabling");
        cx.simulate_click(toggle_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).linear_auto_toggle_state(&repo.path)),
            LinearAutoToggleState::Disabled
        );
        eventually(cx, "autoPickup=false persisted to repo-settings.json", |_| {
            let text = std::fs::read_to_string(&repo_settings_file).unwrap_or_default();
            text.contains("\"autoPickup\": false")
                && text.contains("\"teamKey\": \"TEM\"")
                && text.contains("\"prepareScript\": \"echo hi\"")
        });

        // Click the sidebar toggle again to re-enable auto-pickup (no setup dialog).
        cx.simulate_click(toggle_bounds.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| app.dialog.is_none()));
        assert!(matches!(
            view.read_with(cx, |app, cx| app.core.read(cx).linear_auto_toggle_state(&repo.path)),
            LinearAutoToggleState::Enabled { .. }
        ));
        eventually(cx, "autoPickup=true persisted to repo-settings.json", |_| {
            let text = std::fs::read_to_string(&repo_settings_file).unwrap_or_default();
            text.contains("\"autoPickup\": true") && text.contains("\"prepareScript\": \"echo hi\"")
        });

        // Right-clicking the toggle opens Repository Settings scrolled to Linear without opening repo_menu.
        cx.simulate_mouse_down(toggle_bounds.center(), MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(toggle_bounds.center(), MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| app.repo_menu.is_none()));
        assert!(view.read_with(cx, |app, _| {
            matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::RepoSettings { repo: r, scripts: false, scroll, .. },
                    ..
                }) if r.path == repo.path && scroll.offset().y < px(0.)
            )
        }));
    }

    #[gpui_kit::test]
    fn sidebar_linear_auto_toggle_handles_validation_errors_rapid_clicks_and_uncheck(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::config::RepoSettings;

        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let repo_settings_file = scratch.config.join("repo-settings.json");

        // 1. Re-enabling when available_status collides with in_progress_status opens
        //    Repository Settings with the validation error instead of saving invalid config.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let settings = RepoSettings {
                    linear: Some(LinearRepoConfig {
                        auto_pickup: Some(false),
                        in_progress_status: Some("Todo".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
            });
        });
        view.update_in(cx, |app, window, cx| {
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| {
            matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::RepoSettings { .. },
                    error: Some(err),
                    ..
                }) if err.contains("must be different")
            )
        }));
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).linear_auto_toggle_state(&repo.path)),
            LinearAutoToggleState::Disabled
        );

        // 2. Rapidly toggling ON -> OFF -> ON settles cleanly on the final state on disk.
        view.update_in(cx, |app, window, cx| {
            app.close_dialog(window, cx);
            app.core.update(cx, |core, _| {
                let settings = RepoSettings {
                    linear: Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
            });
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx); // -> false
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx); // -> true
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx); // -> false
        });
        eventually(cx, "rapid toggle sequence settles to autoPickup=false on disk", |cx| {
            let idle = view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                !core.linear_auto.saving_auto_pickup.contains(&repo.path)
                    && core.linear_auto_toggle_state(&repo.path) == LinearAutoToggleState::Disabled
            });
            let text = std::fs::read_to_string(&repo_settings_file).unwrap_or_default();
            idle && text.contains("\"autoPickup\": false")
        });

        // 3. Peeking at the auto-pickup checkbox in an unconfigured repo and unchecking it
        //    before saving leaves the repo unconfigured.
        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                let empty = RepoSettings::default();
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &empty)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), empty);
            });
            app.open_repo_settings_tracker(repo.clone(), window, cx);
        });
        cx.run_until_parked();
        let cb = cx.debug_bounds("repo-linear-auto-pickup").expect("auto-pickup checkbox");
        cx.simulate_click(cb.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        let cb = cx.debug_bounds("repo-linear-auto-pickup").expect("auto-pickup checkbox");
        cx.simulate_click(cb.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "peeking and unchecking leaves repo unconfigured", |cx| {
            view.read_with(cx, |app, cx| {
                app.dialog.is_none()
                    && app.core.read(cx).linear_auto_toggle_state(&repo.path)
                        == LinearAutoToggleState::Unconfigured
            })
        });
    }

    #[gpui_kit::test]
    fn unicode_case_variant_statuses_are_rejected_across_toggle_save_and_polling(
        cx: &mut TestAppContext,
    ) {
        use tempest_core::config::RepoSettings;

        let (scratch, view, cx) = app_on_repo(cx);
        let repo = view.read_with(cx, |app, cx| app.core.read(cx).repos[0].clone());
        let repo_settings_file = scratch.config.join("repo-settings.json");

        // 1. Sidebar auto-pickup toggle rejects stored Unicode case-variant statuses
        //    and opens Repository Settings with the validation error.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let settings = RepoSettings {
                    linear: Some(LinearRepoConfig {
                        auto_pickup: Some(false),
                        available_status: Some("Équipe".into()),
                        in_progress_status: Some("équipe".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                core.manager
                    .as_ref()
                    .unwrap()
                    .lock()
                    .save_repo_settings(&repo.path, &settings)
                    .unwrap();
                core.repo_settings.insert(repo.path.clone(), settings);
            });
        });
        view.update_in(cx, |app, window, cx| {
            app.toggle_repo_linear_auto_pickup(repo.clone(), window, cx);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| {
            matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::RepoSettings { .. },
                    error: Some(err),
                    ..
                }) if err.contains("must be different")
            )
        }));
        assert_eq!(
            view.read_with(cx, |app, cx| app.core.read(cx).linear_auto_toggle_state(&repo.path)),
            LinearAutoToggleState::Disabled
        );
        let on_disk = std::fs::read_to_string(&repo_settings_file).unwrap_or_default();
        assert!(
            on_disk.contains("\"autoPickup\": false"),
            "invalid Unicode case-variant config must not persist autoPickup=true: {on_disk}"
        );

        // 2. Repository Settings Save rejects enabling auto-pickup with Unicode case variants.
        view.update_in(cx, |app, window, cx| {
            if let Some(DialogState { dialog: Dialog::RepoSettings { draft, .. }, error, .. }) =
                &mut app.dialog
            {
                draft.linear.get_or_insert_with(Default::default).auto_pickup = Some(true);
                *error = None;
            }
            app.submit_dialog(window, cx);
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |app, _| {
            matches!(
                &app.dialog,
                Some(DialogState {
                    dialog: Dialog::RepoSettings { .. },
                    error: Some(err),
                    ..
                }) if err.contains("must be different")
            )
        }));

        // 3. Polling rejects a manually-edited colliding Unicode config before calling Linear.
        view.update_in(cx, |app, window, cx| {
            app.close_dialog(window, cx);
            app.core.update(cx, |core, cx| {
                let cfg = LinearRepoConfig {
                    auto_pickup: Some(true),
                    available_status: Some("Équipe".into()),
                    in_progress_status: Some("équipe".into()),
                    ..Default::default()
                };
                core.poll_linear_repo(repo.clone(), IssueTracker::Linear, cfg, cx);
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(!core.linear_auto.in_flight_repos.contains(&repo.path));
            let err = core
                .linear_auto
                .status
                .get(&repo.path)
                .and_then(|s| s.error_text())
                .expect("validation error recorded on poll");
            assert!(err.contains("must be different"), "{err}");
        });
    }

    // Tickets for one operating system, on hosts (`ticket_hosts`).

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

    /// A tracker, and hosts with room for one agent each.
    fn connect(
        view: &gpui_kit::Entity<AppView>,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> (FakeLinear, SourceRepo) {
        let fake = FakeLinear::start();
        connect_fake_linear(&fake, view, cx);
        let repo = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.placement = Some(PlacementConfig {
                    // However busy the machine that runs the tests is.
                    max_load_per_core: Some(64.0),
                    max_working_agents: Some(1),
                    ..Default::default()
                });
                core.repos[0].clone()
            })
        });
        (fake, repo)
    }

    fn add_issue(fake: &FakeLinear, id: &str, text: &str, labels: &[&str]) {
        let mut issue = issue_json(id, "Task", text, &format!("me/{}", id.to_lowercase()));
        let labels: Vec<_> = labels.iter().map(|name| json!({ "name": name })).collect();
        issue["labels"] = json!({ "nodes": labels });
        fake.add_issue(issue);
    }

    /// A ticket as the tracker's client hands it over.
    fn ticket(id: &str, branch: &str) -> tempest_core::issue::IssueDetail {
        let mut issue = issue_json(id, "Task", "Fix it", branch);
        issue["labels"] = json!({ "nodes": [], "pageInfo": { "hasNextPage": false } });
        let issue = serde_json::from_value(issue).unwrap();
        tempest_linear::provider::detail(Default::default(), &issue)
    }

    /// Wait until the one clone kept on hosts is saved as made by Tempest.
    fn wait_for_made_clone(paths: &super::Paths, path: &str, cx: &mut gpui_kit::VisualTestContext) {
        eventually(cx, "the clone is saved as Tempest's own", |_| {
            let saved = tempest_core::hosts::HostFolders::load(paths);
            matches!(&saved.repos[..], [clone] if clone.path == path && clone.managed)
        });
    }

    /// Whether a worktree on a host is in the saved `hosts.json`.
    fn is_saved(paths: &super::Paths, path: &str) -> bool {
        let text = std::fs::read(paths.root().join("hosts.json")).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&text).unwrap();
        let of = |folder: &serde_json::Value, key: &str| folder[key].as_str().unwrap().to_owned();
        saved["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|folder| format!("ssh://{}{}", of(folder, "machine"), of(folder, "path")) == path)
    }

    /// Let the repository pick up tickets, and wait for a poll to end.
    fn poll(
        view: &gpui_kit::Entity<AppView>,
        repo: &SourceRepo,
        max: usize,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> Option<String> {
        let (error, waiting) = poll_for_error(view, repo, max, cx);
        assert_eq!(error, None);
        waiting
    }

    /// [`poll`], returning what went wrong and what tickets wait for.
    fn poll_for_error(
        view: &gpui_kit::Entity<AppView>,
        repo: &SourceRepo,
        max: usize,
        cx: &mut gpui_kit::VisualTestContext,
    ) -> (Option<String>, Option<String>) {
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                let config = LinearRepoConfig {
                    auto_pickup: Some(true),
                    max_concurrent: Some(max),
                    ..Default::default()
                };
                core.repo_settings.entry(repo.path.clone()).or_default().linear = Some(config);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
            });
        });
        wait_for_poll(view, repo, cx);
        view.read_with(cx, |app, cx| {
            let status = app.core.read(cx).linear_auto.status[&repo.path].clone();
            (status.error_text(), status.waiting)
        })
    }

    fn wait_for_poll(
        view: &gpui_kit::Entity<AppView>,
        repo: &SourceRepo,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        eventually(cx, "the poll ends", |cx| {
            view.read_with(cx, |app, cx| {
                !app.core.read(cx).linear_auto.in_flight_repos.contains(&repo.path)
            })
        });
    }

    fn state(fake: &FakeLinear, id: &str) -> String {
        fake.issue_state(id).unwrap()
    }

    /// Make a worktree on a Linux host with nothing in its way.
    fn make_on_linux(
        hosts: &TicketHosts,
        place: TicketPlace,
        issue: &tempest_core::issue::IssueDetail,
    ) -> Result<HostTicketWorktree, String> {
        let nothing = |_: &[_]| None::<std::convert::Infallible>;
        hosts.make(place, &[HostOs::Linux], issue, nothing).map_err(|error| match error {
            NotMade::BeforeStart(error) | NotMade::Failed(error) | NotMade::CannotRecord(error) => {
                error
            }
            NotMade::InTheWay { what, .. } => match what {},
        })
    }

    #[gpui_kit::test]
    fn names_from_a_tracker_are_shown_on_one_line_and_kept_as_they_are(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (fake, repo) = connect(&view, cx);
        add_issue(&fake, "OPS-1\nagain", "Fix it", &[]);
        let todo = json!({ "id": "todo", "name": "Todo", "type": "unstarted", "position": 0.0 });
        let started =
            |name| json!({ "id": "on", "name": name, "type": "started", "position": 1.0 });
        fake.set_team_states("OPS", vec![todo.clone(), started("In\nReview")]);
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("the team has no In Progress status");
        assert_eq!(
            error,
            "OPS-1 AGAIN: Linear team OPS has no status named \"In Progress\". Available statuses: \
             Todo, In Review."
        );
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let told = format!("Linear auto-pickup for {}: {error}", repo.name);
            assert_eq!(core.notice.as_deref(), Some(told.as_str()));
            let skipped = &core.linear_auto.status[&repo.path].skipped;
            assert_eq!(skipped[0].ticket.id, "OPS-1\nAGAIN");
        });

        // What the tracker says is part of the notice too.
        fake.set_team_states("OPS", vec![todo, started("In Progress")]);
        fake.set_update_error(Some("Denied\r\nPicked up TEM-1"));
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        assert_eq!(
            error.as_deref(),
            Some(
                "OPS-1 AGAIN: Linear: Linear: Denied · Picked up TEM-1; rollback incomplete \
                 (could not restore previous status: Linear: Denied · Picked up TEM-1)"
            )
        );
        fake.set_update_error(None);

        // The warning beside one that is picked up says the ID again.
        fake.set_comments_error(Some("timed out\nPicked up TEM-2"));
        poll(&view, &repo, 1, cx);
        view.read_with(cx, |app, cx| {
            let told = app.core.read(cx).notice.as_deref().unwrap_or_default().to_owned();
            let lines: Vec<&str> = told.lines().collect();
            let [picked, warning] = lines[..] else { panic!("{told}") };
            assert!(picked.starts_with("Picked up Linear issue OPS-1 again (Task) in "), "{told}");
            let could_not = "Could not fetch comments for Linear issue OPS-1 again: ";
            assert!(warning.starts_with(could_not), "{told}");
            assert!(warning.ends_with("timed out · Picked up TEM-2"), "{told}");
        });
    }

    #[gpui_kit::test]
    fn a_ticket_for_another_system_is_left_unclaimed_and_holds_nothing_up(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (fake, repo) = connect(&view, cx);
        add_issue(&fake, "TEM-1", "Fix it", &["Bug", "Windows"]);
        add_issue(&fake, "TEM-2", "Fix it", &["linux"]);
        add_issue(&fake, "TEM-3", "Fix it", &["Bug"]);
        add_issue(&fake, "TEM-4", "Fix it", &["linux", "windows", "macOS"]);
        add_issue(&fake, "TEM-5", "Fix it", &["linux"]);
        let waiting = poll(&view, &repo, 5, cx).expect("tickets wait");
        assert_eq!(
            waiting,
            "TEM-1 is only for Windows: herdr-core is not running. 2 more tickets are waiting for \
             their systems."
        );
        for (id, expected) in [
            ("TEM-1", "Todo"),
            ("TEM-2", "Todo"),
            ("TEM-3", "In Progress"),
            ("TEM-4", "In Progress"),
            ("TEM-5", "Todo"),
        ] {
            assert_eq!(state(&fake, id), expected, "{id}");
        }
        assert_eq!(fake.attachment_claim_id("TEM-2"), None);

        // Starting herdr-core would not help a repository that may use no host.
        use tempest_core::config::{AutomaticHosts, AutomaticHostsMode};
        for (mode, why) in [
            (AutomaticHostsMode::ThisMac, "Repository Settings keep this repository's work on"),
            (AutomaticHostsMode::Selected, "no host is selected in Repository Settings."),
        ] {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.repo_settings.entry(repo.path.clone()).or_default().automatic_hosts =
                        Some(AutomaticHosts { mode, hosts: Vec::new() });
                });
            });
            let waiting = poll(&view, &repo, 5, cx).expect("tickets wait");
            assert!(waiting.starts_with(&format!("TEM-1 is only for Windows: {why}")), "{waiting}");
        }
    }

    #[gpui_kit::test]
    fn a_ticket_on_a_host_is_given_back_when_its_launch_cannot_be_saved(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("tb", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        fake.add_file("/files/a/b", PNG);
        let text = format!("Like ![this]({}/a/b)", fake.endpoints.files);
        add_issue(&fake, "TEM-1", &text, &["linux"]);
        let paths = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                core.paths.clone()
            })
        });
        let made = || -> Vec<std::path::PathBuf> {
            let folder = std::fs::read_dir(Path::new(&home).join("tempest/worktrees/repos-app"));
            folder.into_iter().flatten().map(|entry| entry.unwrap().path()).collect()
        };
        let agents = || {
            let running = host.client.list(&Default::default()).unwrap();
            running.iter().filter(|terminal| terminal.is_live()).count()
        };
        let marks = || std::fs::read_dir(paths.root().join(super::UNSTARTED_DIR)).unwrap().count();

        let far = |name: &str| Path::new(&home).join(name);
        let ran = far("ran");
        let settings = tempest_core::config::RepoSettings {
            prepare_script: format!("touch '{}'", ran.display()),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            let manager = app.core.read(cx).manager.clone().unwrap();
            manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
        });

        // 1. Its worktree there is gone again without having been prepared, and
        //    no agent was started.
        block_launches(&paths);
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let missing = format!("Tempest could not save the launch in {}: ", paths.root().display());
        let error = error.expect("the user is told");
        assert!(error.starts_with(&format!("TEM-1: Could not start agent: {missing}")), "{error}");
        assert_eq!(state(&fake, "TEM-1"), "Todo");
        assert_eq!((made().len(), agents(), marks()), (0, 0, 0));
        assert!(!ran.exists());
        assert!(IssueLinkStore::load(&paths).all().is_empty());
        //    The clone stays, and is Tempest's.
        let clone = far("tempest/repos/app").display().to_string();
        wait_for_made_clone(&paths, &clone, cx);
        //    Once the user has deleted it, the next ticket has it made again.
        std::fs::remove_dir_all(&clone).unwrap();
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("the user is told");
        assert!(error.starts_with(&format!("TEM-1: Could not start agent: {missing}")), "{error}");
        assert!(Path::new(&clone).join(".git").exists());
        wait_for_made_clone(&paths, &clone, cx);

        // 2. Where it cannot be taken back, as git there locks it, the agent is
        //    started at once without running the prepare script or copying the
        //    images, and both it and the user are told. This time only its mark
        //    cannot be made. Even if Tempest quits before `hosts.json` is
        //    saved, the started launch stays on record and lists the worktree
        //    on the next run without starting a second agent.
        let (file, folder) =
            (super::pending_launches_path(&paths), paths.root().join(super::UNSTARTED_DIR));
        std::fs::remove_dir_all(&file).unwrap();
        std::fs::remove_dir(&folder).unwrap();
        std::fs::write(&folder, "").unwrap();
        let hosts_file = paths.root().join("hosts.json");
        let hosts_before = std::fs::read(&hosts_file).unwrap();
        std::fs::remove_file(&hosts_file).unwrap();
        std::fs::create_dir_all(hosts_file.join("in the way")).unwrap();
        let hook = far("tempest/repos/app/.git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\ngit worktree lock .\n").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&hook, mode).unwrap();
        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        let [wt_folder] = &made()[..] else { panic!("one worktree: {:?}", made()) };
        let args = wt_folder.join(".args");
        eventually(cx, "the agent starts there", |_| args.exists());
        let args = std::fs::read_to_string(args).unwrap();
        assert!(args.contains("TEM-1") && args.contains(&missing), "{args}");
        assert!(args.contains("prepare script was not run"), "{args}");
        assert!(!wt_folder.join(".tempest/issue-images").exists());
        assert!(!ran.exists(), "not prepared while nothing is on record");
        assert_eq!(agents(), 1);
        let path = format!("ssh://box{}", wt_folder.display());
        let recorded = super::load_pending_launches(&paths).remove(&path).expect("kept on record");
        assert_eq!(recorded.is_started(&paths), Some(true));
        //    Simulate restarting after quitting before `hosts.json` was saved,
        //    with the marks folder still blocked.
        std::fs::remove_dir_all(&hosts_file).unwrap();
        std::fs::write(&hosts_file, &hosts_before).unwrap();
        assert!(!is_saved(&paths, &path));
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.host_folders = tempest_core::hosts::HostFolders::load(&core.paths);
                core.list_started_launches(cx);
            });
        });
        eventually(cx, "it is in the sidebar for good", |_| {
            hosts_file.exists() && is_saved(&paths, &path) && !file.exists()
        });
        assert_eq!(agents(), 1);
        wait_for_made_clone(&paths, &clone, cx);

        //    The same holds for a ticket without images: its started launch is
        //    kept on record until `hosts.json` is saved.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.placement.as_mut().unwrap().max_working_agents = Some(3);
            })
        });
        add_issue(&fake, "TEM-1B", "Fix it without images", &["linux"]);
        let hosts_before = std::fs::read(&hosts_file).unwrap();
        std::fs::remove_file(&hosts_file).unwrap();
        std::fs::create_dir_all(hosts_file.join("in the way")).unwrap();
        assert_eq!(poll(&view, &repo, 2, cx), None);
        assert_eq!(state(&fake, "TEM-1B"), "In Progress");
        let made_now = made();
        let wt_no_images = made_now
            .iter()
            .find(|entry| entry.as_path() != wt_folder.as_path())
            .expect("second worktree")
            .clone();
        let path_no_images = format!("ssh://box{}", wt_no_images.display());
        eventually(cx, "second agent starts there", |_| wt_no_images.join(".args").exists());
        let recorded = super::load_pending_launches(&paths)
            .remove(&path_no_images)
            .expect("ticket without images kept on record");
        assert_eq!(recorded.is_started(&paths), Some(true));
        std::fs::remove_dir_all(&hosts_file).unwrap();
        std::fs::write(&hosts_file, &hosts_before).unwrap();
        assert!(!is_saved(&paths, &path_no_images));
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.host_folders = tempest_core::hosts::HostFolders::load(&core.paths);
                core.list_started_launches(cx);
            });
        });
        eventually(cx, "ticket without images is in the sidebar for good", |_| {
            hosts_file.exists() && is_saved(&paths, &path_no_images) && !file.exists()
        });
        assert_eq!(agents(), 2);
        //    Clean up the extra worktree and its agent so step 3 starts with
        //    only TEM-1's.
        for terminal in host.client.list(&Default::default()).unwrap() {
            if terminal.labels.get(tempest_hc::labels::WORKTREE) == Some(&path_no_images) {
                host.client.kill(&terminal.address).unwrap();
            }
        }
        eventually(cx, "extra agent is gone", |_| agents() == 1);
        tempest_core::placement::release_worktree(&paths, &path_no_images);
        std::fs::remove_dir_all(&wt_no_images).unwrap();
        let folder = wt_folder;
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.folders.retain(|f| f.worktree_path() != path_no_images);
                core.host_folders.save(&core.paths).unwrap();
            })
        });
        let _ =
            super::IssueLinkStore::update_if_changed(&paths, |links| links.remove(&path_no_images));

        // 3. Once the user has deleted the clone but not that worktree, no other
        //    is made for the next ticket: its git would not know the worktree.
        std::fs::remove_dir_all(&clone).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.placement.as_mut().unwrap().max_working_agents = Some(3);
            })
        });
        add_issue(&fake, "TEM-2", "Fix it", &["linux"]);
        let (error, _) = poll_for_error(&view, &repo, 2, cx);
        let error = error.expect("the user is told");
        let kept = format!("its worktree at {} is still there", folder.display());
        assert!(error.starts_with("TEM-2: box: ") && error.contains(&kept), "{error}");
        assert!(!Path::new(&clone).exists() && is_saved(&paths, &path));

        // 4. With that worktree gone too, nothing is cloned where another
        //    repository here with the same remote had its clone.
        std::fs::remove_dir_all(folder).unwrap();
        let another = far("code/app").display().to_string();
        let link_to = |local: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    let mut kept = core.host_folders.repo_at("box", &clone).unwrap().clone();
                    kept.local_repo = Some(local.to_owned());
                    let path = far("tempest/repos/older").display().to_string();
                    let ours = Some(repo.path.clone());
                    core.host_folders.add_repo(HostRepo { path, local_repo: ours, ..kept.clone() });
                    core.host_folders.add_repo(kept);
                })
            })
        };
        link_to("/another", cx);
        let (error, _) = poll_for_error(&view, &repo, 4, cx);
        let error = error.expect("the user is told");
        assert!(error.contains("belongs to another repository"), "{error}");
        assert!(!Path::new(&clone).exists());
        link_to(&repo.path, cx);

        // 5. It is made again, for every ticket of the poll, though it was kept
        //    by another name and another repository has a clone elsewhere.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let made = core.host_folders.repo_at("box", &clone).unwrap().clone();
                core.host_folders.remove_repo("box", &clone);
                let older = far("tempest/repos/older").display().to_string();
                core.host_folders.add_repo(HostRepo { path: older, ..made.clone() });
                core.host_folders.add_repo(HostRepo {
                    path: another.clone(),
                    local_repo: Some("/another".into()),
                    managed: false,
                    ..made
                });
            })
        });
        add_issue(&fake, "TEM-3", "Fix it", &["linux"]);
        std::fs::remove_file(paths.root().join(super::UNSTARTED_DIR)).unwrap();
        assert_eq!(poll(&view, &repo, 4, cx), None);
        for id in ["TEM-2", "TEM-3"] {
            assert_eq!(state(&fake, id), "In Progress", "{id}");
        }
        assert!(ran.exists(), "prepared once launches can be saved again");
        view.read_with(cx, |app, cx| {
            let folders = &app.core.read(cx).host_folders;
            let used = folders.repo_for("box", &repo.path, None).unwrap();
            assert_eq!((&used.path, used.managed), (&clone, true));
            assert_eq!(folders.worktrees_of(used).len(), 3, "the clone and the tickets'");
            let others = folders.repo_at("box", &another).unwrap();
            assert_eq!(others.local_repo.as_deref(), Some("/another"));
        });
    }

    #[gpui_kit::test]
    fn an_unrecorded_host_launch_without_a_prepare_script_warns_nothing_about_preparing(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("up", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        let paths = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                core.paths.clone()
            })
        });
        let settings = tempest_core::config::RepoSettings {
            prepare_script: "   \n".into(),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            let manager = app.core.read(cx).manager.clone().unwrap();
            manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
        });
        let far = |name: &str| Path::new(&home).join(name);
        let made = || -> Vec<std::path::PathBuf> {
            let folder = std::fs::read_dir(far("tempest/worktrees/repos-app"));
            folder.into_iter().flatten().map(|entry| entry.unwrap().path()).collect()
        };

        // First trigger a clone on the host, then lock new worktrees in its
        // post-checkout hook and block recording unstarted marks.
        add_issue(&fake, "TEM-1", "Fix it", &["linux"]);
        block_launches(&paths);
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        assert!(error.is_some());
        assert_eq!(made().len(), 0);

        let (file, marks_dir) =
            (super::pending_launches_path(&paths), paths.root().join(super::UNSTARTED_DIR));
        std::fs::remove_dir_all(&file).unwrap();
        std::fs::remove_dir(&marks_dir).unwrap();
        std::fs::write(&marks_dir, "").unwrap();
        let hook = far("tempest/repos/app/.git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\ngit worktree lock .\n").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&hook, mode).unwrap();

        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        let [folder] = &made()[..] else { panic!("one worktree: {:?}", made()) };
        let args = folder.join(".args");
        eventually(cx, "the agent starts there", |_| args.exists());
        let args = std::fs::read_to_string(args).unwrap();
        assert!(args.contains("TEM-1"), "{args}");
        assert!(!args.contains("prepare script"), "{args}");
        view.read_with(cx, |app, cx| {
            let told = app.core.read(cx).notice.as_deref().unwrap_or_default();
            assert!(!told.contains("prepare script"), "{told}");
        });
        let running = host.client.list(&Default::default()).unwrap();
        assert_eq!(running.iter().filter(|t| t.is_live()).count(), 1);

        // With a prepare script set, it is still skipped while nothing is on
        // record, and both the notice and the agent's prompt say so.
        let ran = far("ran");
        let settings = tempest_core::config::RepoSettings {
            prepare_script: format!("touch '{}'", ran.display()),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            let manager = app.core.read(cx).manager.clone().unwrap();
            manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
            app.core.update(cx, |core, _| {
                core.config.placement.as_mut().unwrap().max_working_agents = Some(3);
            });
        });
        fake.add_file("/files/a/b", PNG);
        let text = format!("Like ![this]({}/a/b)", fake.endpoints.files);
        add_issue(&fake, "TEM-2", &text, &["linux"]);
        assert_eq!(poll(&view, &repo, 2, cx), None);
        assert_eq!(state(&fake, "TEM-2"), "In Progress");
        let second = made()
            .into_iter()
            .find(|entry| entry.as_path() != folder.as_path())
            .expect("second worktree");
        let args = second.join(".args");
        eventually(cx, "second agent starts there", |_| args.exists());
        let args = std::fs::read_to_string(args).unwrap();
        let missing = format!("Tempest could not save the launch in {}: ", paths.root().display());
        assert!(args.contains("TEM-2") && args.contains(&missing), "{args}");
        assert!(args.contains("prepare script was not run"), "{args}");
        assert!(!ran.exists(), "not prepared while nothing is on record");
        view.read_with(cx, |app, cx| {
            let told = app.core.read(cx).notice.as_deref().unwrap_or_default();
            let image = format!("The agent did not get 1 image of Linear issue TEM-2: {missing}");
            let prepare =
                format!("The prepare script was not run for Linear issue TEM-2: {missing}");
            assert!(told.contains(&image), "{told}");
            assert!(told.contains(&prepare), "{told}");
        });
    }

    #[gpui_kit::test]
    fn a_clone_is_not_saved_for_a_host_that_is_not_the_one_it_was_made_on(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some(_host) = linux_host("dh", &scratch, &view, cx) else {
            return;
        };
        let saved = |machine: &str, id: Option<&str>, cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    let known = &core.machines[0];
                    let id = id.unwrap_or(&known.id).to_owned();
                    let repo = HostRepo {
                        machine: machine.into(),
                        path: "/srv/app".into(),
                        name: "app".into(),
                        local_repo: None,
                        origin: None,
                        managed: true,
                    };
                    let on = (known.target.clone(), id);
                    core.made_clones.unbounded_send(MadeClone { repo, on }).unwrap();
                })
            });
            cx.run_until_parked();
            view.read_with(cx, |app, cx| {
                app.core.read(cx).host_folders.repo_at(machine, "/srv/app").is_some()
            })
        };
        assert!(!saved("removed", None, cx));
        assert!(!saved("box", Some("another"), cx));
        assert!(saved("box", None, cx));
    }

    #[gpui_kit::test]
    fn a_ticket_for_linux_is_worked_on_and_finished_on_a_linux_host(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("tk", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        fake.add_file("/files/a/b", PNG);
        let text = format!("Like ![this]({}/a/b)", fake.endpoints.files);
        add_issue(&fake, "TEM-1", &text, &["Linux"]);
        add_issue(&fake, "TEM-2", "Fix it", &["linux"]);
        add_issue(&fake, "TEM-3", "Fix it", &["windows"]);

        // 1. A host is only given work once the user has said it takes any.
        let waiting = poll(&view, &repo, 1, cx).expect("tickets wait");
        assert!(
            waiting.starts_with("TEM-1 is only for Linux: no connected Linux host takes new"),
            "{waiting}"
        );
        assert_eq!(state(&fake, "TEM-1"), "Todo");

        // 2. Then the ticket goes there, and counts against the limit of one.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                assert_eq!(core.ticket_label_of("box"), Some("linux"));
                core.host_folders.set_takes_work("box", true);
            });
        });
        poll(&view, &repo, 1, cx);
        let states = ["TEM-1", "TEM-2", "TEM-3"].map(|id| state(&fake, id));
        assert_eq!(states, ["In Progress", "Todo", "Todo"]);
        let path = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let active = core.active_ticket_identifiers(&repo.id);
            assert_eq!(active.into_iter().collect::<Vec<_>>(), ["TEM-1"]);
            assert!(
                core.worktrees[&repo.id].iter().all(|wt| !core.issue_links.contains_key(&wt.path))
            );
            let told = core.notice.as_deref().unwrap_or_default();
            assert!(told.contains("Picked up Linear issue TEM-1 (Task) in "), "{told}");
            assert!(told.contains(" on box."), "{told}");
            assert!(told.contains("The repository was cloned to"), "{told}");
            let linked = core.host_folders.repos_linked_to(&repo.path).next().expect("the clone");
            assert_eq!(linked.path, format!("{home}/tempest/repos/app"));
            core.issue_links.keys().next().expect("the ticket's worktree").clone()
        });
        let (machine, folder) = path
            .strip_prefix("ssh://box")
            .map(|folder| ("box", folder))
            .expect("a worktree on a host");
        assert_eq!(machine, "box");
        let folder = Path::new(folder);
        let image = folder.join(".tempest/issue-images/image-1.png");
        assert_eq!(std::fs::read(&image).unwrap(), PNG);
        let args = folder.join(".args");
        eventually(cx, "the agent starts there", |_| args.exists());
        let args = std::fs::read_to_string(args).unwrap();
        assert!(
            args.contains("TEM-1") && args.contains(&format!("@{}", image.display())),
            "{args}"
        );
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        assert!(IssueLinkStore::load(&paths).get(&path).is_some());
        let launches = super::pending_launches_path(&paths);
        eventually(cx, "its launch is over", |_| !launches.exists());
        assert!(is_saved(&paths, &path));

        // 3. Archiving the worktree moves the ticket to Done, and its place
        //    goes to the next one.
        view.update_in(cx, |app, window, cx| app.remove_host_folder(&path, window, cx));
        eventually(cx, "the archive dialog is ready", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    app.dialog.as_ref().map(|state| &state.dialog),
                    Some(super::super::dialogs::Dialog::ArchiveHost {
                        probe: super::super::dialogs::HostArchiveProbe::Ready { .. },
                        ..
                    })
                )
            })
        });
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the ticket is done", |_| state(&fake, "TEM-1") == "Done");
        eventually(cx, "the next one is taken", |_| state(&fake, "TEM-2") == "In Progress");
        wait_for_poll(&view, &repo, cx);
        assert!(!folder.exists());
        assert!(IssueLinkStore::load(&paths).get(&path).is_none());
        let running = host.client.list(&Default::default()).unwrap();
        let first = running
            .iter()
            .filter(|terminal| terminal.is_live())
            .find(|terminal| terminal.labels.get(tempest_hc::labels::WORKTREE) == Some(&path));
        assert_eq!(first, None, "its agent ended with it");
        view.read_with(cx, |app, cx| {
            let active = app.core.read(cx).active_ticket_identifiers(&repo.id);
            assert_eq!(active.into_iter().collect::<Vec<_>>(), ["TEM-2"]);
        });
        assert_eq!(state(&fake, "TEM-3"), "Todo");

        // 4. While the next is deleted, another process links its path to another
        //    ticket, which a refresh reads. That link is not the deleted one's.
        let core = view.read_with(cx, |app, _| app.core.clone());
        let path = core.read_with(cx, |core, _| core.issue_links.keys().next().unwrap().clone());
        let another = ticket("TEM-5", "me/task").to_linked();
        let [next, made, read] =
            ["links.json", "made", "read"].map(|name| Path::new(&home).join(name));
        std::fs::write(&next, json!({ &path: another }).to_string()).unwrap();
        let quoted = |path: &Path| tempest_core::agents::shell_quote(&path.to_string_lossy());
        let hook = format!(
            "#!/bin/sh\n[ \"$1\" = prepared ] && grep -q refs/heads/ || exit 0\n\
             cp {} {} && touch {}\n\
             for i in $(seq 500); do [ -e {} ] && exit 0; sleep 0.02; done\n",
            quoted(&next),
            quoted(&paths.issue_links_file()),
            quoted(&made),
            quoted(&read),
        );
        let hooks = Path::new(&home).join("tempest/repos/app/.git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let file = hooks.join("reference-transaction");
        std::fs::write(&file, hook).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&file, mode).unwrap();
        let refresh = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            while !made.exists() {
                assert!(started.elapsed().as_secs() < 30, "nothing was linked");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let late = IssueLinksOnDisk::read(&paths);
            std::fs::write(read, "").unwrap();
            late
        });
        view.update_in(cx, |app, window, cx| app.remove_host_folder(&path, window, cx));
        eventually(cx, "the archive dialog is ready", |cx| {
            view.read_with(cx, |app, _| {
                matches!(
                    app.dialog.as_ref().map(|state| &state.dialog),
                    Some(super::super::dialogs::Dialog::ArchiveHost {
                        probe: super::super::dialogs::HostArchiveProbe::Ready { .. },
                        ..
                    })
                )
            })
        });
        view.update_in(cx, |app, window, cx| app.submit_dialog(window, cx));
        eventually(cx, "the ticket is done", |_| state(&fake, "TEM-2") == "Done");
        cx.run_until_parked();
        core.update(cx, |core, _| {
            assert_eq!(core.issue_links.get(&path), None);
            core.issue_links.show(refresh.join().unwrap());
            assert_eq!(core.issue_links.get(&path), Some(&another));
        });
    }

    /// A Jujutsu repository with a `.git` folder is cloned with git for a
    /// ticket this Mac cannot run, and the agent is told so.
    #[gpui_kit::test]
    fn a_ticket_of_a_colocated_jujutsu_repository_is_worked_on_on_a_host(cx: &mut TestAppContext) {
        let Some((scratch, view, cx)) = app_on_jj_repo(cx, true) else {
            return;
        };
        let Some((_host, home)) = linux_host("tj", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        assert_eq!(repo.vcs_type, VcsType::Jj);
        add_issue(&fake, "TEM-1", "Fix it", &["linux"]);
        add_issue(&fake, "TEM-2", "Fix it", &["linux"]);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.host_folders.set_takes_work("box", true));
        });

        // Without a `.git` folder it waits.
        let set_colocated = |is_colocated: bool, cx: &mut gpui_kit::VisualTestContext| {
            let turn = if is_colocated { "enable" } else { "disable" };
            scratch.jj(&["--quiet", "git", "colocation", turn]);
            view.update(cx, |app, cx| app.refresh_worktrees(cx));
            eventually(cx, "it is seen without a restart", |cx| {
                view.read_with(cx, |app, cx| {
                    app.core.read(cx).repos[0].is_colocated == is_colocated
                })
            });
        };
        set_colocated(false, cx);
        let waiting = poll(&view, &repo, 1, cx).expect("tickets wait");
        assert!(waiting.contains("needs a .git folder beside .jj"), "{waiting}");
        assert_eq!(state(&fake, "TEM-1"), "Todo");

        set_colocated(true, cx);
        poll(&view, &repo, 1, cx);
        assert_eq!(["TEM-1", "TEM-2"].map(|id| state(&fake, id)), ["In Progress", "Todo"]);
        let path = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let active = core.active_ticket_identifiers(&repo.id);
            assert_eq!(active.into_iter().collect::<Vec<_>>(), ["TEM-1"], "it counts");
            core.issue_links.keys().next().expect("the ticket's worktree").clone()
        });
        let folder = path.strip_prefix("ssh://box").expect("a worktree on a host");
        assert!(folder.starts_with(&home) && Path::new(folder).join(".git").is_file());
        let args = Path::new(folder).join(".args");
        eventually(cx, "the agent starts there", |_| args.exists());
        let args = std::fs::read_to_string(args).unwrap();
        assert!(args.contains("TEM-1") && args.contains("not a Jujutsu one"), "{args}");
    }

    #[gpui_kit::test]
    fn a_worktree_on_a_host_is_taken_back_or_its_agent_started_later(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, _home)) = linux_host("tr", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        let (hosts, paths) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                let manager = core.manager.clone().unwrap();
                (core.ticket_hosts(&repo, manager, AgentKind::Claude), core.paths.clone())
            })
        });
        let why = hosts.place(&[HostOs::Windows]).err().expect("no such host");
        assert!(why.contains("no connected Windows host"), "{why}");
        let make = |id: &str| {
            let place = hosts.place(&[HostOs::Windows, HostOs::Linux]);
            let place = place.unwrap_or_else(|why| panic!("{why}"));
            assert!(place.suits(&[]) && place.suits(&[HostOs::Linux]));
            assert!(!place.suits(&[HostOs::Windows]));
            make_on_linux(&hosts, place, &ticket(id, "me/task"))
                .unwrap_or_else(|why| panic!("{why}"))
        };
        let folder_of = |path: &str| path.strip_prefix("ssh://box").unwrap().to_owned();

        // 1. Taken back, it leaves neither folder, branch nor link.
        let first = make("TEM-1");
        assert!(Path::new(&folder_of(&first.path)).exists() && hosts.keeps(&first.path));
        let caller = tempest_control::service::Caller {
            agent_id: None,
            worktree_path: None,
            cwd: repo.path.clone(),
            hc_terminal: None,
            host: None,
        };
        let control =
            tempest_control::service::Control::new(host.client.clone(), paths.clone(), caller);
        assert_eq!(hosts.discard(&first, &control), Ok(None));
        assert!(!Path::new(&folder_of(&first.path)).exists() && !hosts.keeps(&first.path));
        assert_eq!(IssueLinkStore::load(&paths).get(&first.path), None);
        // Taking back a worktree whose branch got a new commit removes the
        // worktree, preserves the branch at the new commit, and returns a
        // notice explaining why the branch was kept.
        let moved_wt = make("TEM-1");
        let moved_folder = folder_of(&moved_wt.path);
        git(Path::new(&moved_folder), &["commit", "-q", "--allow-empty", "-m", "late work"]);
        let late_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&moved_folder)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let kept_notice = hosts.discard(&moved_wt, &control).unwrap().expect("kept branch notice");
        assert!(
            kept_notice.contains("me/task")
                && kept_notice.contains("box")
                && kept_notice.contains(tempest_core::vcs::BRANCH_MOVED_ERROR),
            "{kept_notice}"
        );
        assert!(!Path::new(&moved_folder).exists() && !hosts.keeps(&moved_wt.path));
        let clone_dir = &moved_wt.kept.repo.path;
        let kept_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/me/task"])
                .current_dir(clone_dir)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        assert_eq!(kept_oid, late_oid, "discard must preserve a branch with a new commit");
        git(Path::new(clone_dir), &["branch", "-q", "-D", "me/task"]);
        // The host has room for one, which the first no longer takes.
        let again = make("TEM-1");
        assert_eq!(again.path, first.path, "its names are free again");
        let why = hosts.place(&[HostOs::Linux]).err().expect("no room for another");
        assert!(why.contains("box is busy"), "{why}");

        // 2. Tempest ended before the agent was started, while it copied the
        //    ticket's image: the next poll copies it again and starts the
        //    agent, and the worktree is listed, though the remote's address
        //    has changed here since. One that is gone from the host is
        //    forgotten.
        let made_from = again.made_from.remote.clone().expect("the clone's remote");
        assert!(!made_from.contains("team"), "it says nothing of the address: {made_from}");
        let pending = |id: &str, path: &str| {
            json!({
                "tracker": "linear", "repoId": repo.id, "repoPath": repo.path,
                "worktreePath": path, "issueLabel": id, "issueTitle": "Task",
                "agentKind": "claude", "prompt": "Go on with it", "hostRemote": made_from,
                "answersCleaned": true,
            })
        };
        git(&scratch.repo, &["remote", "set-url", "origin", "git@example.test:new/name.git"]);
        let gone = format!("{}-gone", again.path);
        // Another project is where a third was, from another service of the
        // same server.
        let other = format!("{}-other\nplace", again.path);
        let other_folder = folder_of(&other);
        std::fs::create_dir_all(&other_folder).unwrap();
        git(Path::new(&other_folder), &["init", "-q"]);
        let origin = "ssh://git@example.test:2223/team/app.git";
        git(Path::new(&other_folder), &["remote", "add", "origin", origin]);
        fake.add_file("/files/a/b", PNG);
        add_issue(&fake, "TEM-1", &format!("Like ![this]({}/a/b)", fake.endpoints.files), &[]);
        fake.set_issue_state("TEM-1", "In Progress");
        let folder = folder_of(&again.path);
        let half = format!("{folder}/.tempest/issue-images/image-1.png.part");
        std::fs::create_dir_all(Path::new(&half).parent().unwrap()).unwrap();
        std::fs::write(&half, &PNG[..4]).unwrap();
        let mut copying = pending("TEM-1", &again.path);
        copying["imagesOf"] = json!(ticket("TEM-1", "me/task").to_linked());
        // A fourth is only a folder now.
        let plain = format!("{}-plain", again.path);
        std::fs::create_dir_all(folder_of(&plain)).unwrap();
        let left = json!({
            &again.path: copying,
            &gone: pending("TEM-2", &gone),
            &other: pending("TEM-3", &other),
            &plain: pending("TEM-4", &plain),
        });
        let file = paths.root().join("linear-pending-launches.json");
        std::fs::write(&file, left.to_string()).unwrap();
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        // The user hears of each one that is given up.
        let not_ours = |id: &str, folder: &str| {
            format!(
                "{id}: Its agent was not started: {} on box is no longer a worktree of this \
                 repository.",
                folder.replace('\n', " ")
            )
        };
        let given_up =
            [not_ours("TEM-3", &other_folder), not_ours("TEM-4", &folder_of(&plain))].join("\n");
        assert_eq!(error.as_ref(), Some(&given_up));
        view.read_with(cx, |app, cx| {
            let told = app.core.read(cx).notice.as_deref().unwrap_or_default();
            assert!(told.starts_with("Resumed agent for Linear issue TEM-1 "), "{told}");
            assert!(told.ends_with(&given_up), "{told}");
        });
        eventually(cx, "nothing is left to start or list", |_| !file.exists());
        assert!(is_saved(&paths, &again.path));
        let args = Path::new(&folder).join(".args");
        eventually(cx, "the agent starts", |_| args.exists());
        let args = std::fs::read_to_string(args).unwrap();
        let image = format!("{folder}/.tempest/issue-images-2/image-1.png");
        assert!(args.contains(&format!("- @{image} (this")), "{args}");
        assert_eq!(std::fs::read(&image).unwrap(), PNG);
        assert_eq!(std::fs::read(&half).unwrap(), PNG[..4], "it is left alone");
        view.read_with(cx, |app, cx| {
            let own = app.core.read(cx).worktrees_on_hosts(&repo.path);
            assert!(own.contains(&again.path) && !own.contains(&other), "{own:?}");
        });
        assert!(!Path::new(&other_folder).join(".args").exists());

        // 3. One git cannot read is kept until it can.
        std::fs::write(format!("{other_folder}/.git/config"), "[remote").unwrap();
        let left = json!({ &other: pending("TEM-3", &other) });
        std::fs::write(&file, left.to_string()).unwrap();
        let (error, _) = poll_for_error(&view, &repo, 2, cx);
        let error = error.expect("it is not started");
        assert!(
            error.starts_with("TEM-3: Could not resume pending agent: box: ")
                && error.contains("bad config"),
            "{error}"
        );
        let is_kept = |path: &str| {
            let left: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            left.get(path).is_some()
        };
        assert!(is_kept(&other));
        //    So is one in a folder that may not be looked into, or that
        //    links into one.
        use std::os::unix::fs::PermissionsExt;
        let shut = format!("{other_folder}/shut");
        std::fs::create_dir_all(format!("{shut}/task")).unwrap();
        let mode = |mode| {
            std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        std::os::unix::fs::symlink(format!("{shut}/task"), format!("{other_folder}/link")).unwrap();
        for within in ["shut/task", "link"].map(|name| format!("{other}/{name}")) {
            let left = json!({ &within: pending("TEM-3", &within) });
            std::fs::write(&file, left.to_string()).unwrap();
            mode(0o000);
            let (error, _) = poll_for_error(&view, &repo, 2, cx);
            mode(0o700);
            let error = error.expect("it is not started");
            assert!(error.contains("box could not say whether"), "{within}: {error}");
            assert!(is_kept(&within));
        }

        // 4. Tempest ended after the agent was started and before its
        //    worktree was listed: it is listed now, without another agent.
        let agents = || {
            let running = host.client.list(&Default::default()).unwrap();
            let there = |labels: &std::collections::BTreeMap<String, String>| {
                labels.get(tempest_hc::labels::WORKTREE) == Some(&again.path)
            };
            running.iter().filter(|terminal| terminal.is_live() && there(&terminal.labels)).count()
        };
        assert_eq!(agents(), 1);
        let listing = paths.root().join("hosts.json");
        let forget = |cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.host_folders.folders.clear();
                    core.host_folders.repos.clear();
                    core.host_folders.save(&core.paths).unwrap();
                });
            });
            assert!(!is_saved(&paths, &again.path));
        };
        // Put a launch on record, whose agent was started or was not.
        let record = |path: &str, started: bool| {
            let mark = super::mark_unstarted(&paths).unwrap();
            if started {
                std::fs::remove_file(super::unstarted_mark(&paths, &mark)).unwrap();
            }
            let mut launch = pending("TEM-1", path);
            launch["unstarted"] = json!(mark.to_string());
            std::fs::write(&file, json!({ path: launch }).to_string()).unwrap();
        };
        let on_record = |path: &str| {
            let launches = super::load_pending_launches(&paths);
            launches.get(path).and_then(|launch| launch.is_started(&paths))
        };
        // What the app does every few seconds. Once an agent was started,
        // pickup need not be on for its worktree to be listed.
        let tick = |pickup: bool, cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    let settings = core.repo_settings.entry(repo.path.clone()).or_default();
                    settings.linear.as_mut().unwrap().auto_pickup = Some(pickup);
                    core.linear_auto.listed_started = None;
                    core.linear_auto.last_poll.clear();
                    core.poll_linear_auto(cx);
                    assert_eq!(core.linear_auto.in_flight_repos.contains(&repo.path), pickup);
                });
            });
            eventually(cx, "it has looked", |cx| {
                view.read_with(cx, |app, cx| {
                    let auto = &app.core.read(cx).linear_auto;
                    auto.listed_started.is_some() && auto.in_flight_repos.is_empty()
                })
            });
        };
        let told = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).notice.as_deref().unwrap_or_default().to_owned()
            })
        };
        forget(cx);
        record(&again.path, false);
        poll(&view, &repo, 2, cx);
        eventually(cx, "it is listed for good", |_| !file.exists());
        assert!(is_saved(&paths, &again.path));
        let drawn = std::rc::Rc::new(std::cell::Cell::new(0));
        view.update(cx, |app, cx| {
            let drawn = drawn.clone();
            cx.observe(&app.core, move |_, _, _| drawn.set(drawn.get() + 1)).detach();
        });
        for pickup in [true, false] {
            forget(cx);
            record(&again.path, true);
            drawn.set(0);
            tick(pickup, cx);
            eventually(cx, "it is listed for good", |_| !file.exists());
            assert!(is_saved(&paths, &again.path), "pickup: {pickup}");
            assert!(drawn.get() > 0, "the sidebar shows it");
        }
        assert_eq!(agents(), 1);
        //    A poll that is under way does not hold it up.
        let polling = |under_way: bool, cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    let polled = &mut core.linear_auto.in_flight_repos;
                    if under_way {
                        polled.insert(repo.path.clone());
                        core.list_started_launches(cx);
                    } else {
                        polled.remove(&repo.path);
                    }
                });
            });
        };
        forget(cx);
        record(&again.path, true);
        polling(true, cx);
        eventually(cx, "it is listed for good", |_| !file.exists());
        polling(false, cx);
        assert_eq!(agents(), 1);
        //    While it cannot be told whether it was started, it is kept to
        //    be looked at again, even by a repository at its limit.
        forget(cx);
        record(&again.path, false);
        let marks = paths.root().join(super::UNSTARTED_DIR);
        let marks_mode = |mode| {
            std::fs::set_permissions(&marks, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        marks_mode(0o000);
        poll(&view, &repo, 2, cx);
        view.read_with(cx, |app, cx| {
            let auto = &app.core.read(cx).linear_auto;
            assert!(auto.has_pending_launches.contains(&repo.path));
        });
        assert!(file.exists() && !is_saved(&paths, &again.path));
        marks_mode(0o700);
        poll(&view, &repo, 2, cx);
        eventually(cx, "it is listed for good", |_| !file.exists());
        assert_eq!(agents(), 1);
        //    The user hears why one cannot be listed, once.
        let within = format!("{other}/shut/task");
        record(&within, true);
        mode(0o000);
        tick(false, cx);
        let why = told(cx);
        assert!(
            why.starts_with("Could not list the worktree of TEM-1: box could not say whether"),
            "{why}"
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.show_notice("Something else".into(), cx));
        });
        tick(false, cx);
        mode(0o700);
        assert_eq!(told(cx), "Something else");
        assert_eq!(on_record(&within), Some(true));
        //    One that has moved since is not among those listed, even if its
        //    path still is as another repository's.
        for anothers in [false, true] {
            let mut kept = again.kept.clone();
            kept.listed.worktrees.retain(|listed| !again.path.ends_with(&listed.path));
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    let mut folder = core.host_folders.find(&again.path).unwrap().clone();
                    folder.repo = Some("/srv/another".into());
                    let mut another = kept.repo.clone();
                    another.path = "/srv/another".into();
                    core.host_folders.folders.clear();
                    core.host_folders.repos.clear();
                    if anothers {
                        core.host_folders.add_repo(another);
                        core.host_folders.folders.push(folder);
                    }
                    core.host_folders.save(&core.paths).unwrap();
                });
            });
            record(&again.path, true);
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| core.keep_on_host(&again.path, &kept, cx));
            });
            let repo_there = format!("\"path\": \"{}\"", kept.repo.path);
            eventually(cx, "its repository is saved", |_| {
                std::fs::read_to_string(&listing).unwrap().contains(&repo_there)
            });
            cx.run_until_parked();
            assert_eq!(on_record(&again.path), Some(true), "another's: {anothers}");
            assert_eq!(is_saved(&paths, &again.path), anothers);
            // For the next round.
            forget(cx);
            tick(false, cx);
            eventually(cx, "it is listed again", |_| !file.exists());
        }
        //    While that cannot be saved, it stays on record.
        forget(cx);
        record(&again.path, false);
        std::fs::remove_file(&listing).unwrap();
        std::fs::create_dir_all(listing.join("in the way")).unwrap();
        poll(&view, &repo, 2, cx);
        eventually(cx, "saving fails", |cx| told(cx).contains("Could not save SSH host settings"));
        assert_eq!(on_record(&again.path), Some(true));
        std::fs::remove_dir_all(&listing).unwrap();
        tick(false, cx);
        eventually(cx, "it is saved after all", |_| !file.exists());
        assert!(is_saved(&paths, &again.path));
        assert_eq!(agents(), 1);
        // An agent that runs there keeps its worktree.
        assert!(hosts.discard(&again, &control).unwrap_err().contains("is running"));
    }

    /// A script that ends the line to the host it runs on, whose core keeps its
    /// state in `far_state`, and works on.
    fn cut_the_line(far_state: &Path) -> String {
        let link = far_state.join("link.pid");
        format!(
            "touch '{0}.down'\nlink=$(cat '{0}')\npkill -P $link\nkill $link\nsleep 20\n",
            link.display()
        )
    }

    #[gpui_kit::test]
    fn a_ticket_waits_for_its_agent_when_its_host_is_lost_while_it_prepares(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("tn", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        let (manager, paths) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                (core.manager.clone().unwrap(), core.paths.clone())
            })
        });
        let set_script = |prepare_script: String| {
            let settings =
                tempest_core::config::RepoSettings { prepare_script, ..Default::default() };
            manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
        };
        let told = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).notice.as_deref().unwrap_or_default().to_owned()
            })
        };

        set_script(cut_the_line(host.far_state_dir()));
        add_issue(&fake, "TEM-1", "Fix it", &["linux"]);
        poll(&view, &repo, 1, cx);
        let notice = told(cx);
        let why = "but could not start agent: The prepare script could not be run: ";
        assert_eq!(notice.matches(why).count(), 1, "{notice}");
        assert_eq!(notice.matches("The prepare script").count(), 1, "said once: {notice}");
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        let launches = super::load_pending_launches(&paths);
        let [(path, launch)] = &launches.iter().collect::<Vec<_>>()[..] else {
            panic!("one launch: {launches:?}");
        };
        assert!(launch.unprepared && launch.is_started(&paths) == Some(false));
        let args = Path::new(path.strip_prefix("ssh://box").unwrap()).join(".args");
        assert!(!args.exists());
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(!core.trees.contains_key(*path), "no tab while launch is on record");
            assert!(
                core.first_prompts.keys().all(|(wt, _)| wt != *path),
                "no orphaned first prompt while launch is on record"
            );
            assert!(core.has_unstarted_pending_launch(path));
        });

        // Once the host is back it is prepared, and the agent started.
        let ready = Path::new(&home).join("ready");
        set_script(format!("[ -e .args ] || touch '{}'", ready.display()));
        host.reachable(true);
        eventually(cx, "the host is back", |_| {
            let machines = host.client.machines().unwrap();
            machines.iter().any(|machine| machine.name == "box" && machine.is_connected())
        });
        poll(&view, &repo, 1, cx);
        eventually(cx, "the agent starts", |_| args.exists());
        assert!(ready.exists(), "prepared before that");
        eventually(cx, "nothing is left to start", |_| {
            !super::pending_launches_path(&paths).exists()
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let tree = core.trees.get(*path).expect("resumed agent tab");
            let tabs: Vec<_> =
                tree.all_panes().into_iter().flat_map(|pane| pane.tabs.iter()).collect();
            assert_eq!(tabs.len(), 1, "only the resumed agent tab: {tabs:?}");
            assert_eq!(tabs[0].kind, tempest_core::types::PaneTabKind::Claude);
            assert!(tabs[0].reattach, "resumed tab reattaches to the launched terminal");
            assert!(
                core.first_prompts.keys().all(|(wt, _)| wt != *path),
                "resumed launch leaves no stale first prompt"
            );
        });
    }

    #[gpui_kit::test]
    fn opening_a_worktree_with_an_unstarted_launch_opens_a_shell_not_an_unprompted_agent(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let (fake, repo) = connect(&view, cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());

        // 1. Local pending launch: opening the worktree before recovery opens a
        //    shell even when the default pane is an agent, and an unreadable
        //    pending-launches file does not erase what is already known.
        let local_wt = scratch.worktree.clone();
        let other_wt = format!("{local_wt}-other");
        let mut local_launch = super::PendingLinearLaunch {
            tracker: IssueTracker::Linear,
            repo_id: repo.id.clone(),
            repo_path: repo.path.clone(),
            worktree_path: local_wt.clone(),
            issue_label: "TEM-9".into(),
            issue_title: "Local pending".into(),
            agent_kind: AgentKind::Claude,
            prompt: "WORK_ON_TEM_9".into(),
            unprepared: false,
            prepare_warning: None,
            jj_bookmark: None,
            comments: 0,
            images_of: None,
            images_warning: None,
            made_from: Default::default(),
            state: super::LaunchState::Unstarted,
            answers_cleaned: true,
            extra: Default::default(),
        };
        local_launch.record_new(&paths).unwrap();
        let on_record = super::LaunchesOnRecord::read(&paths);
        assert!(on_record.worktrees().is_empty(), "worktrees() stays host-only");
        assert!(on_record.has_unstarted(&local_wt));
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.config.default_pane_kind = Some(tempest_core::types::PaneTabKind::Claude);
                core.trees.remove(&local_wt);
                core.show_launches_on_record(on_record, cx);
                assert!(core.has_unstarted_pending_launch(&local_wt));
                // Corrupting the file on disk must not wipe what is already known.
                std::fs::write(super::pending_launches_path(&paths), "{bad json").unwrap();
                core.show_launches_on_record(super::LaunchesOnRecord::read(&paths), cx);
                assert!(core.has_unstarted_pending_launch(&local_wt));

                core.ensure_worktree_tree(&local_wt, cx);
                let tabs: Vec<_> = core.trees[&local_wt]
                    .all_panes()
                    .into_iter()
                    .flat_map(|pane| pane.tabs.iter().map(|tab| tab.kind))
                    .collect();
                assert_eq!(tabs, [tempest_core::types::PaneTabKind::Shell]);

                // A worktree without a pending launch still opens the configured agent.
                core.ensure_worktree_tree(&other_wt, cx);
                let other_tabs: Vec<_> = core.trees[&other_wt]
                    .all_panes()
                    .into_iter()
                    .flat_map(|pane| pane.tabs.iter().map(|tab| tab.kind))
                    .collect();
                assert_eq!(other_tabs, [tempest_core::types::PaneTabKind::Claude]);
            });
        });
        std::fs::remove_file(super::pending_launches_path(&paths)).unwrap();

        // 2. Host pending launch (with herdr-core): opening the worktree while
        //    its host is down opens a shell, so when the host returns pickup
        //    still prepares and starts the ticket's agent once with its prompt.
        let Some((host, home)) = linux_host("tp", &scratch, &view, cx) else {
            return;
        };
        let manager = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                core.config.default_pane_kind = Some(tempest_core::types::PaneTabKind::Claude);
                core.manager.clone().unwrap()
            })
        });
        let set_script = |prepare_script: String| {
            let settings =
                tempest_core::config::RepoSettings { prepare_script, ..Default::default() };
            manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
        };

        set_script(cut_the_line(host.far_state_dir()));
        add_issue(&fake, "TEM-1", "Fix it", &["linux"]);
        poll(&view, &repo, 1, cx);
        let launches = super::load_pending_launches(&paths);
        let [(path, _)] = &launches.iter().collect::<Vec<_>>()[..] else {
            panic!("one launch: {launches:?}");
        };
        let args = Path::new(path.strip_prefix("ssh://box").unwrap()).join(".args");
        assert!(!args.exists());

        // User opens the worktree while its launch is still on record.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                assert!(!core.trees.contains_key(*path));
                assert!(core.has_unstarted_pending_launch(path));
                core.ensure_worktree_tree(path, cx);
                let tabs: Vec<_> = core.trees[*path]
                    .all_panes()
                    .into_iter()
                    .flat_map(|pane| pane.tabs.iter().map(|tab| tab.kind))
                    .collect();
                assert_eq!(tabs, [tempest_core::types::PaneTabKind::Shell]);
            });
        });

        // Host comes back and pickup resumes the ticket's agent with its prompt.
        let ready = Path::new(&home).join("ready");
        set_script(format!("[ -e .args ] || touch '{}'", ready.display()));
        host.reachable(true);
        eventually(cx, "the host is back", |_| {
            let machines = host.client.machines().unwrap();
            machines.iter().any(|machine| machine.name == "box" && machine.is_connected())
        });
        poll(&view, &repo, 1, cx);
        eventually(cx, "the agent starts with the ticket prompt", |_| args.exists());
        assert!(ready.exists(), "prepared before starting the agent");
        let given = std::fs::read_to_string(&args).unwrap();
        assert!(given.contains("TEM-1"), "prompt carries the ticket: {given}");
        eventually(cx, "nothing is left to start", |_| {
            !super::pending_launches_path(&paths).exists()
        });
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let tabs: Vec<_> = core.trees[*path]
                .all_panes()
                .into_iter()
                .flat_map(|pane| pane.tabs.iter())
                .collect();
            let kinds: Vec<_> = tabs.iter().map(|tab| tab.kind).collect();
            assert_eq!(
                kinds,
                [tempest_core::types::PaneTabKind::Shell, tempest_core::types::PaneTabKind::Claude,]
            );
            assert!(tabs[1].reattach);
            assert!(!core.has_unstarted_pending_launch(path));
        });
    }

    #[gpui_kit::test]
    fn a_refresh_during_recovery_keeps_the_shell_fallback_until_the_resumed_tab_is_added(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let (fake, repo) = connect(&view, cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let wt = scratch.worktree.clone();
        let gone_wt = format!("{wt}-gone");
        let make_pending = |path: &str, label: &str| super::PendingLinearLaunch {
            tracker: IssueTracker::Linear,
            repo_id: repo.id.clone(),
            repo_path: repo.path.clone(),
            worktree_path: path.into(),
            issue_label: label.into(),
            issue_title: "Local pending".into(),
            agent_kind: AgentKind::Claude,
            prompt: "WORK_ON_TEM_9".into(),
            unprepared: false,
            prepare_warning: None,
            jj_bookmark: None,
            comments: 0,
            images_of: None,
            images_warning: None,
            made_from: Default::default(),
            state: super::LaunchState::Unstarted,
            answers_cleaned: true,
            extra: Default::default(),
        };
        make_pending(&wt, "TEM-9").record_new(&paths).unwrap();
        make_pending(&gone_wt, "TEM-10").record_new(&paths).unwrap();

        // Signal once recovery has dropped the records on disk and the poll has
        // moved on to querying the tracker, before the poll finishes and
        // reconciles the recovered tab onto the main thread.
        let (reached, is_reached) = futures::channel::oneshot::channel::<()>();
        fake.before_answering("query Issues(", move || {
            let _ = reached.send(());
        });

        let checked_during_recovery = Arc::new(AtomicBool::new(false));
        let checked_flag = checked_during_recovery.clone();
        let paths_in_flight = paths.clone();
        let wt_in_flight = wt.clone();
        let gone_in_flight = gone_wt.clone();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.config.default_pane_kind = Some(tempest_core::types::PaneTabKind::Claude);
                core.trees.remove(&wt);
                core.show_launches_on_record(super::LaunchesOnRecord::read(&paths), cx);
                core.repo_settings.entry(repo.path.clone()).or_default().linear =
                    Some(LinearRepoConfig {
                        auto_pickup: Some(true),
                        max_concurrent: Some(2),
                        ..Default::default()
                    });
                core.linear_auto.recovered_on_startup.remove(&repo.path);
                core.trigger_linear_pickup_for_repo(&repo.path, true, cx);

                // As soon as recovery has dropped the records on disk, simulate
                // a concurrent refresh completing and the user opening both the
                // recovered worktree (still guarded until reconciled) and an
                // abandoned worktree (no longer guarded once dropped).
                cx.spawn(async move |this, cx| {
                    if is_reached.await.is_ok() {
                        assert!(super::load_pending_launches(&paths_in_flight).is_empty());
                        let refreshed = super::LaunchesOnRecord::read(&paths_in_flight);
                        let _ = this.update(cx, |core, cx| {
                            core.show_launches_on_record(refreshed, cx);
                            assert!(core.has_unstarted_pending_launch(&wt_in_flight));
                            assert!(
                                !core.has_unstarted_pending_launch(&gone_in_flight),
                                "abandoned launch does not keep the shell fallback"
                            );
                            core.ensure_worktree_tree(&wt_in_flight, cx);
                            let tabs: Vec<_> = core.trees[&wt_in_flight]
                                .all_panes()
                                .into_iter()
                                .flat_map(|pane| pane.tabs.iter().map(|tab| tab.kind))
                                .collect();
                            assert_eq!(tabs, [tempest_core::types::PaneTabKind::Shell]);
                        });
                        checked_flag.store(true, Ordering::SeqCst);
                    }
                })
                .detach();
            });
        });

        wait_for_poll(&view, &repo, cx);
        assert!(checked_during_recovery.load(Ordering::SeqCst));
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(core.linear_auto.in_flight_recovered_worktrees.is_empty());
            assert!(!core.has_unstarted_pending_launch(&wt));
            let tabs: Vec<_> =
                core.trees[&wt].all_panes().into_iter().flat_map(|pane| pane.tabs.iter()).collect();
            let kinds: Vec<_> = tabs.iter().map(|tab| tab.kind).collect();
            assert_eq!(
                kinds,
                [tempest_core::types::PaneTabKind::Shell, tempest_core::types::PaneTabKind::Claude,]
            );
            assert!(
                core.first_prompts
                    .get(&(wt.clone(), tabs[1].terminal_id.clone().unwrap()))
                    .is_some_and(|p| p.contains("WORK_ON_TEM_9"))
            );
        });
    }

    /// Tempest ends while a host prepares a ticket's worktree: the next run
    /// prepares it again, and only then starts the agent.
    #[gpui_kit::test]
    fn a_prepare_script_that_was_cut_off_is_run_again_before_the_agent_starts(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("tq", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        let (manager, paths) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                (core.manager.clone().unwrap(), core.paths.clone())
            })
        });
        let file = super::pending_launches_path(&paths);
        // The script notes each run and what was on record by then, and leaves
        // the worktree on a branch of its own.
        let far = |name: &str| Path::new(&home).join(name);
        let (runs, noted) = (far("runs"), far("noted"));
        let set_script = |then: &str| {
            let prepare_script = format!(
                "[ ! -e .args ] || echo late >> '{runs}'\necho run >> '{runs}'\n\
                 cp '{}' '{}'\ngit switch -q -c run-$(grep -c run '{runs}')\n{then}",
                file.display(),
                noted.display(),
                runs = runs.display(),
            );
            let settings =
                tempest_core::config::RepoSettings { prepare_script, ..Default::default() };
            manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
        };
        let ran = || std::fs::read_to_string(&runs).unwrap();
        let told = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).notice.as_deref().unwrap_or_default().to_owned()
            })
        };

        // 1. Its launch is on record before the script runs, with all that the
        //    next run has to know.
        set_script("");
        fake.add_file("/files/a/b", PNG);
        let text = format!("Like ![this]({}/a/b)", fake.endpoints.files);
        add_issue(&fake, "TEM-1", &text, &["linux"]);
        poll(&view, &repo, 1, cx);
        assert_eq!(ran(), "run\n");
        assert!(!told(cx).contains("prepare script"), "{}", told(cx));
        eventually(cx, "its launch is over", |_| !file.exists());
        let left: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&noted).unwrap()).unwrap();
        let [(path, launch)] = &left.as_object().unwrap().iter().collect::<Vec<_>>()[..] else {
            panic!("one launch: {left}");
        };
        assert_eq!(launch["unprepared"], true);
        assert_eq!(launch["hostNewClone"], format!("{home}/tempest/repos/app"));
        assert!(launch["imagesOf"].is_object(), "{launch}");
        let folder = path.strip_prefix("ssh://box").expect("it is on the host");
        let args = Path::new(folder).join(".args");
        eventually(cx, "the agent starts there", |_| args.exists());

        // As it is when Tempest starts again after it ended while the script
        // ran: no agent, a half prepared worktree, and nothing in the sidebar.
        let cut_off = |cx: &mut gpui_kit::VisualTestContext| {
            let agents = || {
                let running = host.client.list(&Default::default()).unwrap();
                let there = |terminal: &tempest_hc::HcTerminal| {
                    terminal.labels.get(tempest_hc::labels::WORKTREE) == Some(*path)
                };
                running.into_iter().filter(|t| t.is_live() && there(t)).collect::<Vec<_>>()
            };
            for agent in agents() {
                host.client.kill(&agent.address).unwrap();
            }
            eventually(cx, "its agent is gone", |_| agents().is_empty());
            let _ = std::fs::remove_file(&args);
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.host_folders.folders.clear();
                    core.host_folders.repos.clear();
                    core.linear_auto.recovered_on_startup.clear();
                    core.notice.clear();
                });
            });
            let mark = launch["unstarted"].as_str().unwrap().parse().unwrap();
            std::fs::write(super::unstarted_mark(&paths, &mark), "").unwrap();
            std::fs::write(&file, left.to_string()).unwrap();
        };

        // 2. The next run prepares it again, and then starts the agent with the
        //    ticket's images. The clone is in the sidebar, and the branch that
        //    the script left the worktree on.
        cut_off(cx);
        poll(&view, &repo, 1, cx);
        assert_eq!(ran(), "run\nrun\n");
        let notice = told(cx);
        assert!(notice.starts_with("Resumed agent for Linear issue TEM-1 "), "{notice}");
        let again = "Tempest had not seen the prepare script finish, so it ran it before starting \
                     the agent.";
        assert!(notice.contains(again), "{notice}");
        eventually(cx, "the agent starts", |_| args.exists());
        let image = format!("- @{folder}/.tempest/issue-images-2/image-1.png (this");
        let given = std::fs::read_to_string(&args).unwrap();
        assert!(given.contains(&image), "{given}");
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.host_folders.find(path).unwrap().branch.as_deref(), Some("run-2"));
            let clones: Vec<_> = core.host_folders.repos_linked_to(&repo.path).collect();
            assert!(matches!(clones[..], [clone] if clone.managed), "{clones:?}");
        });
        eventually(cx, "it is listed for good", |_| !file.exists());

        // 3. It is not run in another project that was put there since.
        cut_off(cx);
        let clone = far("tempest/repos/app");
        let set_remote = |url: &str| git(&clone, &["remote", "set-url", "origin", url]);
        set_remote("git@example.test:team/another.git");
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("it is given up");
        assert!(error.starts_with("TEM-1: Its agent was not started: "), "{error}");
        assert_eq!(ran(), "run\nrun\n");
        set_remote("git@example.test:team/app.git");

        // 4. The line to the host is lost while it runs: no agent is started in
        //    what is half prepared, and it is run once more when the host is back.
        cut_off(cx);
        set_script(&cut_the_line(host.far_state_dir()));
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("it is not started");
        let why = "TEM-1: Could not resume pending agent: The prepare script could not be run: ";
        assert!(error.starts_with(why), "{error}");
        assert_eq!(ran(), "run\n".repeat(3));
        let waits = super::load_pending_launches(&paths).remove(*path).expect("a record");
        assert!(waits.unprepared && !args.exists());

        // 5. One that fails is told of, and does not keep the agent from
        //    starting, as when the worktree is made.
        //    Not with the sign-in of an address it names.
        set_script("echo no room at https://me:s3cret@example.test/app; exit 3");
        host.reachable(true);
        eventually(cx, "the host is back", |_| {
            let machines = host.client.machines().unwrap();
            machines.iter().any(|machine| machine.name == "box" && machine.is_connected())
        });
        poll(&view, &repo, 1, cx);
        assert_eq!(ran(), "run\n".repeat(4));
        let notice = told(cx);
        let failed = format!(
            "{again} Prepare script failed (exit 3): · no room at https://…@example.test/app"
        );
        assert!(notice.contains(&failed), "{notice}");
        eventually(cx, "the agent starts", |_| args.exists());
    }

    /// Put launches of earlier runs on record, each with its worktree, ticket,
    /// repository, and whether its agent was started, and link the tickets.
    fn leave_launches(
        paths: &super::Paths,
        launches: &[(&str, &str, &SourceRepo, bool)],
        made_from: &MadeFrom,
    ) {
        let mut left = serde_json::Map::new();
        for (path, id, repo, started) in launches {
            let mark = super::mark_unstarted(paths).unwrap();
            if *started {
                std::fs::remove_file(super::unstarted_mark(paths, &mark)).unwrap();
            }
            let launch = json!({
                "tracker": "linear", "repoId": repo.id, "repoPath": repo.path,
                "worktreePath": path, "issueLabel": id, "issueTitle": "Task",
                "agentKind": "claude", "prompt": "Go on with it", "answersCleaned": true,
                "hostRemote": made_from.remote, "hostCommit": made_from.commit,
                "hostNewClone": made_from.new_clone, "unstarted": mark.to_string(),
            });
            left.insert((*path).to_owned(), launch);
            let linked = ticket(id, "me/task").to_linked();
            IssueLinkStore::update(paths, |links| links.set(path, linked)).unwrap();
        }
        let left = serde_json::Value::Object(left).to_string();
        std::fs::write(super::pending_launches_path(paths), left).unwrap();
    }

    #[gpui_kit::test]
    fn a_launch_of_an_earlier_run_counts_before_its_worktree_is_listed(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (fake, repo) = connect(&view, cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        for id in ["TEM-1", "TEM-2", "TEM-3"] {
            add_issue(&fake, id, "Fix it", &[]);
        }
        // Nothing in the tracker says that a ticket was taken.
        let poll = |max: usize, cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    let config = LinearRepoConfig {
                        auto_pickup: Some(true),
                        max_concurrent: Some(max),
                        move_to_in_progress: Some(false),
                        ..Default::default()
                    };
                    core.repo_settings.entry(repo.path.clone()).or_default().linear = Some(config);
                    core.trigger_linear_pickup_for_repo(&repo.path, true, cx);
                });
            });
            wait_for_poll(&view, &repo, cx);
            view.read_with(cx, |app, cx| {
                let mut taken: Vec<_> =
                    app.core.read(cx).active_ticket_identifiers(&repo.id).into_iter().collect();
                taken.sort();
                taken
            })
        };
        let none: [&str; 0] = [];
        // The number in the sidebar and in Settings.
        let shown = |repo: &SourceRepo, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| app.core.read(cx).taken_ticket_places(repo))
        };
        let core = |change: &dyn Fn(&mut super::AppCore), cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| app.core.update(cx, |core, _| change(core)));
        };
        let load_links = |core: &mut super::AppCore| {
            core.issue_links.show(IssueLinksOnDisk::read(&paths));
        };

        // 1. Its agent was started, or that cannot be found out: it takes up the
        //    only place.
        let path = "ssh://box/home/me/task";
        for started in [true, false] {
            leave_launches(&paths, &[(path, "TEM-1", &repo, started)], &MadeFrom::default());
            core(&load_links, cx);
            assert_eq!(poll(1, cx), none, "started: {started}");
            assert_eq!(shown(&repo, cx), 1, "started: {started}");
        }
        // 2. Another repository's takes no place here, but its ticket is taken.
        let another = SourceRepo { id: "another".into(), path: "/another".into(), ..repo.clone() };
        core(&|core| core.repos.push(another.clone()), cx);
        leave_launches(&paths, &[(path, "TEM-1", &another, true)], &MadeFrom::default());
        assert_eq!(poll(1, cx), ["TEM-2"]);
        assert_eq!((shown(&repo, cx), shown(&another, cx)), (1, 1));
        // 3. With one more place, one more ticket is taken, and not the same.
        leave_launches(&paths, &[(path, "TEM-1", &repo, true)], &MadeFrom::default());
        assert_eq!(poll(2, cx), ["TEM-2"]);
        assert_eq!(shown(&repo, cx), 2);
        assert_eq!(poll(3, cx), ["TEM-2", "TEM-3"]);
        assert_eq!((shown(&repo, cx), shown(&another, cx)), (3, 0));
        // 4. One that waits for another repository's pickup to start its agent
        //    counts while that is on. Off, nothing sees to it.
        let pickup = |on: bool, cx: &mut gpui_kit::VisualTestContext| {
            let config = LinearRepoConfig { auto_pickup: Some(on), ..Default::default() };
            let set = |core: &mut super::AppCore| {
                let settings = core.repo_settings.entry(another.path.clone()).or_default();
                settings.linear = Some(config.clone());
            };
            core(&set, cx);
        };
        leave_launches(&paths, &[(path, "TEM-1", &another, false)], &MadeFrom::default());
        pickup(true, cx);
        assert_eq!(poll(5, cx), ["TEM-2", "TEM-3"]);
        assert_eq!((shown(&repo, cx), shown(&another, cx)), (2, 1));
        pickup(false, cx);
        assert_eq!(shown(&another, cx), 0);
        assert_eq!(poll(5, cx), ["TEM-1", "TEM-2", "TEM-3"]);
        // 5. Nor does anything see to one whose repository was removed.
        add_issue(&fake, "TEM-4", "Fix it", &[]);
        let path = "ssh://box/home/me/another";
        leave_launches(&paths, &[(path, "TEM-4", &another, true)], &MadeFrom::default());
        core(&load_links, cx);
        assert_eq!(poll(5, cx), ["TEM-1", "TEM-2", "TEM-3"]);
        assert_eq!(shown(&another, cx), 1);
        core(&|core| core.repos.retain(|repo| repo.path != another.path), cx);
        assert_eq!(shown(&another, cx), 0);
        assert_eq!(poll(5, cx), ["TEM-1", "TEM-2", "TEM-3", "TEM-4"]);
        assert_eq!(shown(&repo, cx), 4);
    }

    #[gpui_kit::test]
    fn a_place_taken_by_a_launch_on_record_is_shown_from_the_start(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (_fake, repo) = connect(&view, cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let show = |read: super::LaunchesOnRecord, cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    core.show_launches_on_record(read, cx);
                    core.taken_ticket_places(&repo)
                })
            })
        };
        let nothing_yet = super::LaunchesOnRecord::read(&paths);

        // 1. What is loaded at startup has it, before any check for tickets.
        let made_from = MadeFrom::default();
        let there = ("ssh://box/home/me/task", "TEM-1", &repo, true);
        leave_launches(&paths, &[there], &made_from);
        let loaded = crate::app_view::load(paths.clone(), false);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.issue_links.show(loaded.issue_links));
        });
        assert_eq!(show(loaded.launches_on_record, cx), 1);
        // 2. One here is in the list of worktrees for as long as it is there.
        leave_launches(&paths, &[there, ("/gone", "TEM-2", &repo, false)], &made_from);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.issue_links.show(IssueLinksOnDisk::read(&paths));
            });
        });
        assert_eq!(show(super::LaunchesOnRecord::read(&paths), cx), 1);
        // 3. A reading that comes in late does not take the place of a newer.
        assert_eq!(show(nothing_yet, cx), 1);
        // 4. Once it is off the record, the place is free, whatever is left of
        //    its link.
        super::forget_started_launch(&paths, there.0);
        assert_eq!(show(super::LaunchesOnRecord::read(&paths), cx), 0);
    }

    #[gpui_kit::test]
    fn a_refresh_that_comes_in_late_undoes_no_link(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (fake, repo) = connect(&view, cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let paths = core.read_with(cx, |core, _| core.paths.clone());

        // 1. One that began before a ticket was taken leaves its place taken.
        add_issue(&fake, "TEM-7", "Fix it", &[]);
        let before = (super::LaunchesOnRecord::read(&paths), IssueLinksOnDisk::read(&paths));
        assert_eq!(poll(&view, &repo, 1, cx), None);
        core.update(cx, |core, cx| {
            assert_eq!(core.taken_ticket_places(&repo), 1);
            core.show_launches_on_record(before.0, cx);
            core.issue_links.show(before.1);
            assert_eq!(core.taken_ticket_places(&repo), 1);
        });

        // 2. One that began while its worktree was being archived does not bring
        //    the link back.
        let (path, between) = core.update(cx, |core, cx| {
            let path = core.issue_links.keys().next().expect("the ticket's worktree").clone();
            let worktree = core.worktrees[&repo.id].iter().find(|wt| wt.path == path);
            let worktree = worktree.unwrap().clone();
            core.archive_worktree_now(worktree, None, Default::default(), cx);
            (path, IssueLinksOnDisk::read(&core.paths))
        });
        eventually(cx, "the worktree is archived", |cx| {
            core.read_with(cx, |core, _| core.worktrees[&repo.id].iter().all(|wt| wt.path != path))
        });
        core.update(cx, |core, _| {
            core.issue_links.show(between);
            assert!(!core.issue_links.contains_key(&path));
        });

        //    One that began later has the link of a worktree made at that path
        //    while the tracker was still being told.
        add_issue(&fake, "TEM-8", "Fix it", &[]);
        assert_eq!(poll(&view, &repo, 1, cx), None);
        let (path, issue, worktree) = core.read_with(cx, |core, _| {
            let (path, issue) = core.issue_links.iter().next().expect("the ticket's worktree");
            let worktree = core.worktrees[&repo.id].iter().find(|wt| wt.path == *path);
            (path.clone(), issue.clone(), worktree.unwrap().clone())
        });
        let (late, read_later) = std::sync::mpsc::channel();
        let (disk, at, again) = (paths.clone(), path.clone(), issue.clone());
        fake.before_answering("query IssueWithStates(", move || {
            IssueLinkStore::update(&disk, |links| links.set(&at, again)).unwrap();
            late.send(IssueLinksOnDisk::read(&disk)).unwrap();
        });
        core.update(cx, |core, cx| {
            // Nothing else is to ask the tracker.
            core.repo_settings.clear();
            core.archive_worktree_now(worktree, None, Default::default(), cx);
        });
        eventually(cx, "the worktree is archived", |cx| {
            core.read_with(cx, |core, _| core.worktrees[&repo.id].iter().all(|wt| wt.path != path))
        });
        core.update(cx, |core, _| {
            core.issue_links.show(read_later.try_recv().expect("the tracker was asked"));
            assert_eq!(core.issue_links.get(&path), Some(&issue));
        });

        //    One that could not be saved as a worktree's is not shown as that.
        add_issue(&fake, "TEM-9", "Fix it", &[]);
        core.update(cx, |core, _| core.issue_links = Default::default());
        std::fs::write(paths.issue_links_file(), "{corrupt").unwrap();
        poll_for_error(&view, &repo, 1, cx);
        assert_eq!(state(&fake, "TEM-9"), "In Progress");
        core.read_with(cx, |core, _| assert!(core.issue_links.is_empty()));
        std::fs::remove_file(paths.issue_links_file()).unwrap();

        // 3. Nor that of a worktree that is gone from its host, also when it was
        //    back before the link was off the disk.
        let path = "ssh://box/home/me/task";
        for comes_in_before in [true, false] {
            leave_launches(&paths, &[(path, "TEM-1", &repo, true)], &MadeFrom::default());
            let mut between = core.update(cx, |core, cx| {
                core.issue_links.show(IssueLinksOnDisk::read(&paths));
                core.forget_host_issues(&[path.to_owned()], cx);
                assert!(!core.issue_links.contains_key(path));
                let mut between = Some(IssueLinksOnDisk::read(&paths));
                if comes_in_before {
                    core.issue_links.show(between.take().unwrap());
                    assert!(core.issue_links.contains_key(path));
                }
                between
            });
            eventually(cx, "it is off the disk", |_| {
                IssueLinkStore::load(&paths).get(path).is_none()
            });
            cx.run_until_parked();
            core.update(cx, |core, _| {
                between.take().map(|late| core.issue_links.show(late));
                assert!(!core.issue_links.contains_key(path), "{comes_in_before}");
            });
        }
        //    One made there since is for another ticket, which stays.
        leave_launches(&paths, &[(path, "TEM-1", &repo, true)], &MadeFrom::default());
        core.update(cx, |core, _| core.issue_links.show(IssueLinksOnDisk::read(&paths)));
        let another = ticket("TEM-2", "me/task").to_linked();
        IssueLinkStore::update(&paths, |links| links.set(path, another.clone())).unwrap();
        let late = core.update(cx, |core, cx| {
            core.forget_host_issues(&[path.to_owned()], cx);
            IssueLinksOnDisk::read(&paths)
        });
        cx.run_until_parked();
        core.update(cx, |core, _| {
            core.issue_links.show(late);
            assert_eq!(core.issue_links.get(path), Some(&another));
        });
    }

    #[gpui_kit::test]
    fn a_launch_of_an_earlier_run_counts_until_it_is_given_up(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, _home)) = linux_host("tl", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        let (hosts, paths) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                // The host has room for more than the repository may have.
                core.config.placement.as_mut().unwrap().max_working_agents = Some(5);
                let manager = core.manager.clone().unwrap();
                (core.ticket_hosts(&repo, manager, AgentKind::Claude), core.paths.clone())
            })
        });
        let place = hosts.place(&[HostOs::Linux]).unwrap_or_else(|why| panic!("{why}"));
        let made = make_on_linux(&hosts, place, &ticket("TEM-1", "me/task"))
            .unwrap_or_else(|why| panic!("{why}"));
        add_issue(&fake, "TEM-2", "Fix it", &["linux"]);

        // 1. The poll that starts its agent takes no other ticket for its place,
        //    and neither does one that finds it at work.
        for resumed in [true, false] {
            leave_launches(&paths, &[(&made.path, "TEM-1", &repo, false)], &made.made_from);
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.host_folders.folders.clear();
                    core.host_folders.repos.clear();
                    core.linear_auto.recovered_on_startup.clear();
                    core.issue_links.show(IssueLinksOnDisk::read(&paths));
                    core.notice.clear();
                });
            });
            poll(&view, &repo, 1, cx);
            assert_eq!(state(&fake, "TEM-2"), "Todo", "resumed: {resumed}");
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let told = core.notice.as_deref().unwrap_or_default();
                assert_eq!(told.starts_with("Resumed agent for Linear issue TEM-1 "), resumed);
                assert!(core.active_ticket_identifiers(&repo.id).contains("TEM-1"));
            });
            let file = super::pending_launches_path(&paths);
            eventually(cx, "it is listed for good", |_| !file.exists());
            // The clone is still known as one Tempest made.
            let saved = tempest_core::hosts::HostFolders::load(&paths);
            let clones: Vec<_> = saved.repos_linked_to(&repo.path).collect();
            assert!(matches!(clones[..], [clone] if clone.managed), "{clones:?}");
        }

        // 2. One whose worktree is gone, or is another's by now, takes no place:
        //    the other ticket is taken in the same poll.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.folders.clear();
                core.issue_links = Default::default();
            });
        });
        let _ = IssueLinkStore::update(&paths, |links| links.remove(&made.path)).unwrap();
        let folder = made.path.strip_prefix("ssh://box").unwrap();
        let (gone, plain) = (format!("{}-gone", made.path), format!("{}-plain", made.path));
        std::fs::create_dir_all(format!("{folder}-plain")).unwrap();
        let left = [(&*gone, "TEM-3", &repo, false), (&*plain, "TEM-4", &repo, false)];
        leave_launches(&paths, &left, &made.made_from);
        // As they are read every few seconds.
        let read_again = |cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    core.issue_links.show(IssueLinksOnDisk::read(&paths));
                    core.show_launches_on_record(super::LaunchesOnRecord::read(&paths), cx);
                    core.taken_ticket_places(&repo)
                })
            })
        };
        assert_eq!(read_again(cx), 2);
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("one is given up");
        assert!(error.starts_with("TEM-4: Its agent was not started: "), "{error}");
        assert_eq!(state(&fake, "TEM-2"), "In Progress");
        let shown = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| app.core.read(cx).taken_ticket_places(&repo))
        };
        assert_eq!(shown(cx), 1, "only TEM-2 has a place");

        // 3. Nor does one whose agent was started, once its worktree is gone.
        eventually(cx, "TEM-2 is listed for good", |_| {
            !super::pending_launches_path(&paths).exists()
        });
        leave_launches(&paths, &[(&gone, "TEM-3", &repo, true)], &made.made_from);
        assert_eq!(read_again(cx), 2);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| core.list_started_launches(cx));
        });
        eventually(cx, "its place is free", |cx| shown(cx) == 1);
    }

    #[gpui_kit::test]
    fn a_waiting_agent_is_not_started_in_another_project_put_where_the_clone_was(
        cx: &mut TestAppContext,
    ) {
        use crate::app_view::ticket_hosts::Found;

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("ty", &scratch, &view, cx) else {
            return;
        };
        let (_fake, repo) = connect(&view, cx);
        let ticket_hosts = |cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.host_folders.set_takes_work("box", true);
                    core.ticket_hosts(&repo, core.manager.clone().unwrap(), AgentKind::Claude)
                })
            })
        };
        let make = |id: &str, cx: &mut gpui_kit::VisualTestContext| {
            let hosts = ticket_hosts(cx);
            let place = hosts.place(&[HostOs::Linux]).unwrap_or_else(|why| panic!("{why}"));
            make_on_linux(&hosts, place, &ticket(id, &format!("me/{id}")))
                .unwrap_or_else(|why| panic!("{why}"))
        };
        let made = make("TEM-1", cx);
        // The sidebar links the clone to the repository.
        let paths = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.keep_on_host(&made.path, &made.kept, cx);
                assert!(core.host_folders.repos_linked_to(&repo.path).next().is_some());
                core.paths.clone()
            })
        });
        let clone = format!("{home}/tempest/repos/app");
        let clone = Path::new(&clone);
        let folder_of = |path: &str| path.strip_prefix("ssh://box").unwrap().to_owned();
        let set_remote = |url: Option<&str>| {
            let _ = std::process::Command::new("git")
                .args(["remote", "remove", "origin"])
                .current_dir(clone)
                .output();
            if let Some(url) = url {
                git(clone, &["remote", "add", "origin", url]);
            }
        };
        let own = "git@example.test:team/app.git";
        let new_clone = Some(clone.display().to_string());
        assert_eq!(made.made_from, MadeFrom { new_clone, ..MadeFrom::remote(own) });
        // One that was linked without a remote is known by what is in it.
        tempest_core::placement::release_worktree(&paths, &made.path);
        set_remote(None);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.host_folders.repos[0].origin = None);
        });
        let without = make("TEM-2", cx);
        let known = |path: &str, made_from: &MadeFrom, cx: &mut gpui_kit::VisualTestContext| {
            let hosts = ticket_hosts(cx);
            match hosts.find(path, made_from).unwrap() {
                Found::Kept(kept) => {
                    hosts.not_to_start_in(&kept.repo, kept.remote.as_deref(), made_from).unwrap()
                }
                _ => panic!("the link says that it is the repository's"),
            }
        };
        assert!(without.made_from.remote.is_none() && without.made_from.commit.is_some());
        assert_eq!(known(&without.path, &without.made_from, cx), None);

        // Someone puts another project there, with a worktree at the same path.
        let folder = folder_of(&made.path);
        for gone in [clone, Path::new(&folder), Path::new(&folder_of(&without.path))] {
            std::fs::remove_dir_all(gone).unwrap();
        }
        std::fs::create_dir_all(clone).unwrap();
        git(clone, &["init", "-q", "-b", "main"]);
        let who = ["-c", "user.name=Tester", "-c", "user.email=t@example.com"];
        let commit = ["-c", "commit.gpgsign=false", "commit", "-q", "--allow-empty", "-m", "other"];
        git(clone, &[&who[..], &commit[..]].concat());
        git(clone, &["worktree", "add", "-q", "-b", "task", &folder]);

        let file = paths.root().join("linear-pending-launches.json");
        let record = |made_from: &MadeFrom, started: bool| {
            let mark = super::mark_unstarted(&paths).unwrap();
            if started {
                std::fs::remove_file(super::unstarted_mark(&paths, &mark)).unwrap();
            }
            let launch = json!({
                "tracker": "linear", "repoId": repo.id, "repoPath": repo.path,
                "worktreePath": made.path, "issueLabel": "TEM-1", "issueTitle": "Task",
                "agentKind": "claude", "prompt": "Go on with it", "answersCleaned": true,
                "hostRemote": made_from.remote, "hostCommit": made_from.commit,
                "hostNewClone": made_from.new_clone, "unstarted": mark.to_string(),
            });
            std::fs::write(&file, json!({ &made.path: launch }).to_string()).unwrap();
        };
        let agents = || {
            let running = host.client.list(&Default::default()).unwrap();
            let there = |labels: &std::collections::BTreeMap<String, String>| {
                labels.get(tempest_hc::labels::WORKTREE) == Some(&made.path)
            };
            running.iter().filter(|terminal| terminal.is_live() && there(&terminal.labels)).count()
        };

        // 1. The agent is not started there, whether the project has a remote
        //    or none, and the user hears why.
        let another = "git@example.test:team/another.git";
        let changed = "is not what it was when its worktree was made.";
        let unknown = "has no remote it can be known by, and nothing else shows that its worktree \
                       was made there.";
        for (remote, made_from, why) in [
            (Some(another), &made.made_from, changed),
            (Some(another), &without.made_from, changed),
            (None, &made.made_from, changed),
            (None, &without.made_from, unknown),
            (None, &MadeFrom::default(), unknown),
        ] {
            set_remote(remote);
            record(made_from, false);
            let (error, _) = poll_for_error(&view, &repo, 1, cx);
            let error = error.expect("it is not started");
            assert!(
                error.starts_with("TEM-1: Its agent was not started: ") && error.ends_with(why),
                "{remote:?}, {made_from:?}: {error}"
            );
            assert!(!file.exists(), "it is given up");
            assert_eq!(agents(), 0);
        }

        // 2. The link goes for a clone that had that remote all along, and for
        //    one of the repository's own. Another port can be another server,
        //    and another case another repository.
        for (remote, made_from, starts) in [
            (another, MadeFrom::remote(another), true),
            ("https://example.test/team/app", MadeFrom::remote(another), true),
            ("https://example.test/team/App", MadeFrom::remote(another), false),
            ("ssh://git@example.test:2222/team/app.git", MadeFrom::remote(another), false),
        ] {
            set_remote(Some(remote));
            assert_eq!(known(&made.path, &made_from, cx).is_none(), starts, "{remote}");
        }

        // 3. While the repository's own cannot be read here, the launch is kept.
        //    What git says of it does not pass for a line of Tempest's.
        set_remote(Some("https://example.test/team/app"));
        record(&MadeFrom::remote(another), false);
        let config = scratch.repo.join(".git/config");
        let good = std::fs::read_to_string(&config).unwrap();
        let named = scratch.repo.join(".git/bad\nPicked up TEM-9");
        std::fs::write(&named, "[remote").unwrap();
        let include = "[include]\n\tpath = \"bad\\nPicked up TEM-9\"\n";
        std::fs::write(&config, format!("{good}{include}")).unwrap();
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        std::fs::write(&config, good).unwrap();
        let error = error.expect("it is not started");
        assert!(
            error.starts_with("TEM-1: Could not resume pending agent: the remote of ")
                && error.contains("bad config")
                && error.contains("\n    Picked up TEM-9"),
            "{error}"
        );
        assert!(file.exists());
        assert_eq!(agents(), 0);
        poll(&view, &repo, 1, cx);
        eventually(cx, "nothing is left to start or list", |_| !file.exists());
        assert_eq!(agents(), 1);

        // 4. An agent that was started is there, whatever has become of the
        //    remote: its worktree is only listed. That does not make the clone
        //    one for new tickets: the remote on record stays. Nor is it the one
        //    that Tempest made, though it was saved as that, whether or not this
        //    was the launch it was cloned for.
        set_remote(Some(another));
        let on_record = crate::app_view::ticket_hosts::on_record(own);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.repos[0].origin.clone_from(&on_record);
            });
        });
        let later = MadeFrom { new_clone: None, ..made.made_from.clone() };
        for (made_from, started) in
            [(&made.made_from, false), (&made.made_from, true), (&later, true)]
        {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| core.host_folders.repos[0].managed = true);
            });
            record(made_from, started);
            if started {
                view.update(cx, |app, cx| {
                    app.core.update(cx, |core, cx| core.list_started_launches(cx));
                });
            } else {
                poll(&view, &repo, 1, cx);
            }
            eventually(cx, "it is listed", |_| !file.exists());
            assert!(is_saved(&paths, &made.path), "started: {started}");
            view.read_with(cx, |app, cx| {
                let clone = &app.core.read(cx).host_folders.repos[0];
                assert_eq!((&clone.origin, clone.managed), (&on_record, false), "{made_from:?}");
            });
        }
        assert_eq!(agents(), 1);
        view.read_with(cx, |app, cx| {
            let told = app.core.read(cx).notice.as_deref().unwrap_or_default();
            assert!(!told.contains("Could not list"), "{told}");
        });

        // 5. It is the clone's own remote that tells, not one that only the
        //    worktree has.
        git(clone, &["config", "extensions.worktreeConfig", "true"]);
        git(clone, &["config", "--unset", "remote.origin.url"]);
        for (of_clone, of_worktree, managed) in [(another, own, false), (own, another, true)] {
            for (dir, url) in [(clone, of_clone), (Path::new(&folder), of_worktree)] {
                git(dir, &["config", "--worktree", "remote.origin.url", url]);
            }
            let Ok(Found::Kept(kept)) = ticket_hosts(cx).find(&made.path, &made.made_from) else {
                panic!("the link says that it is the repository's");
            };
            let remote = kept.remote.expect("the worktree's remote");
            assert_eq!(MadeFrom::remote(&remote), MadeFrom::remote(of_worktree));
            assert_eq!(kept.repo.managed, managed, "{of_clone}");
        }

        // 6. A clone of which only the worktrees are used has the remote it had.
        git(clone, &["config", "--worktree", "core.bare", "true"]);
        let Ok(Found::Kept(kept)) = ticket_hosts(cx).find(&made.path, &made.made_from) else {
            panic!("its worktree is still there");
        };
        assert_eq!(kept.clone_remote, on_record);
    }

    #[gpui_kit::test]
    fn a_waiting_agent_is_started_in_the_very_folder_that_was_looked_at(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("tz", &scratch, &view, cx) else {
            return;
        };
        let (_fake, repo) = connect(&view, cx);
        let hosts = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                core.ticket_hosts(&repo, core.manager.clone().unwrap(), AgentKind::Claude)
            })
        });
        let place = hosts.place(&[HostOs::Linux]).unwrap_or_else(|why| panic!("{why}"));
        let made = make_on_linux(&hosts, place, &ticket("TEM-1", "me/task"))
            .unwrap_or_else(|why| panic!("{why}"));
        let paths = view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.keep_on_host(&made.path, &made.kept, cx);
                core.paths.clone()
            })
        });
        let clone = format!("{home}/tempest/repos/app");
        let folder = made.path.strip_prefix("ssh://box").unwrap();
        // A folder's name can end in a space.
        let spaced = format!("{folder} ");
        git(Path::new(&clone), &["worktree", "add", "-q", "-b", "spaced", &spaced]);
        let spaced_path = format!("{} ", made.path);
        let file = paths.root().join("linear-pending-launches.json");
        let record = || {
            let launch = json!({
                "tracker": "linear", "repoId": repo.id, "repoPath": repo.path,
                "worktreePath": spaced_path, "issueLabel": "TEM-1", "issueTitle": "Task",
                "agentKind": "claude", "prompt": "Go on with it", "answersCleaned": true,
                "hostRemote": made.made_from.remote,
            });
            std::fs::write(&file, json!({ &spaced_path: launch }).to_string()).unwrap();
        };
        let args = |folder: &str| Path::new(folder).join(".args");
        eventually(cx, "the worktree is listed", |_| is_saved(&paths, &made.path));

        // 1. Another project is put there while the launch is prepared, which
        //    asks the host for Tempest's helpers.
        let helper = Path::new(&home).join(".local/share/tempest/bin/tempest");
        std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
        let another = "git@example.test:team/another.git";
        let script = format!("#!/bin/sh\ngit -C '{clone}' remote set-url origin {another}\n");
        std::fs::write(&helper, script).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&helper, mode).unwrap();
        record();
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("it is not started");
        assert!(
            error.starts_with("TEM-1: Its agent was not started: the remote of ")
                && error.ends_with(" is not what it was when its worktree was made."),
            "{error}"
        );
        assert!(!file.exists(), "it is given up");
        std::fs::remove_file(&helper).unwrap();
        let own = "git@example.test:team/app.git";
        git(Path::new(&clone), &["remote", "set-url", "origin", own]);

        // 2. It is started in that folder, not in the one without the space.
        record();
        poll(&view, &repo, 1, cx);
        eventually(cx, "the agent starts", |_| args(&spaced).exists());
        assert!(!args(folder).exists());
        eventually(cx, "it is listed for good", |_| !file.exists());
        assert!(is_saved(&paths, &spaced_path));
    }

    #[gpui_kit::test]
    fn a_host_that_cannot_take_a_ticket_is_passed_over(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("tu", &scratch, &view, cx) else {
            return;
        };
        let (_fake, repo) = connect(&view, cx);
        let linux = [HostOs::Linux];
        let refusal = |hosts: &TicketHosts| hosts.place(&linux).err().expect("no host");
        let hosts = |cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.host_folders.set_takes_work("box", true);
                    core.ticket_hosts(&repo, core.manager.clone().unwrap(), AgentKind::Claude)
                })
            })
        };

        // 1. Something else is where the clone would be: the worktree cannot
        //    be made, and the host is not tried again in this poll.
        let blocked = format!("{home}/tempest/repos/app");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(format!("{blocked}/file"), "").unwrap();
        let this_poll = hosts(cx);
        let place = this_poll.place(&linux).unwrap_or_else(|why| panic!("{why}"));
        let issue = ticket("TEM-1", "me/task");
        let why = make_on_linux(&this_poll, place, &issue).err().expect("no worktree");
        assert!(why.starts_with("box: ") && why.contains("already there"), "{why}");
        assert!(refusal(&this_poll).contains("no connected Linux host"));
        // The next poll asks again, and the room was let go.
        assert!(hosts(cx).place(&linux).is_ok());
        //    One that has its clone but not its worktree is not ruled out:
        //    the next ticket can still go there.
        std::fs::remove_dir_all(&blocked).unwrap();
        let in_the_way = format!("{home}/tempest/worktrees");
        std::fs::write(&in_the_way, "").unwrap();
        let this_poll = hosts(cx);
        let place = this_poll.place(&linux).unwrap_or_else(|why| panic!("{why}"));
        let other = ticket("TEM-2", "me/other");
        let why = make_on_linux(&this_poll, place, &other).err().expect("no room for it");
        assert!(why.starts_with("box: ") && why.contains("tempest/worktrees"), "{why}");
        std::fs::remove_file(&in_the_way).unwrap();
        let place = this_poll.place(&linux).unwrap_or_else(|why| panic!("{why}"));
        let made = make_on_linux(&this_poll, place, &issue).unwrap_or_else(|why| panic!("{why}"));
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        tempest_core::placement::release_worktree(&paths, &made.path);

        // 2. The clone there is another local repository's.
        let mut clone = made.kept.repo.clone();
        assert_eq!(clone.path, blocked);
        clone.local_repo = Some("/elsewhere/app".into());
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.add_repo(clone);
            })
        });
        assert!(refusal(&hosts(cx)).contains("belongs to another repository"));
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.unlink_local_repo("/elsewhere/app");
            })
        });
        assert!(hosts(cx).place(&linux).is_ok());

        // 3. It would have to be sent what may be a token to clone the
        //    repository, and nobody is there to ask. With a clone it is not.
        let token = "a1b2c3d4e5f6a7b8c9d0";
        let address = format!("https://example.test/{token}/team/app.git");
        git(&scratch.repo, &["remote", "set-url", "origin", &address]);
        let why = refusal(&hosts(cx));
        assert!(why.contains("https://example.test/…/team/app.git, looks like"), "{why}");
        assert!(!why.contains(token), "{why}");
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.repos[0].local_repo = Some(repo.path.clone());
            });
        });
        assert!(hosts(cx).place(&linux).is_ok());
        git(&scratch.repo, &["remote", "set-url", "origin", "git@example.test:team/app.git"]);

        // 4. The name leads to another machine than the one that was asked
        //    what it runs: that one is asked, and runs what this Mac does.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.machines[0].id = "another".into());
        });
        assert!(refusal(&hosts(cx)).contains("no connected Linux host"));
    }

    #[gpui_kit::test]
    fn a_windows_host_is_asked_for_the_agent_as_a_launch_would(cx: &mut TestAppContext) {
        use crate::app_view::ticket_hosts::{TicketHosts, TicketHostsParts, hosts_that_say};
        use tempest_control::windows_agent;
        use tempest_core::hosts::{self, HostFolders};
        use tempest_core::types::VcsType;

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, _home)) = linux_host("tw", &scratch, &view, cx) else {
            return;
        };
        let machine = host.client.machines().unwrap().remove(0);
        let place = |program: &'static str, code: i32, said: &'static str| {
            let hosts = view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let mut folders = HostFolders::default();
                folders.set_takes_work("box", true);
                let runner = hosts_that_say(program, code, said);
                let identity = (machine.target.clone(), machine.id.clone());
                TicketHosts::new(TicketHostsParts {
                    core: Some((host.client.clone(), runner)),
                    manager: core.manager.clone().unwrap(),
                    paths: core.paths.clone(),
                    // However busy the machine that runs the tests is.
                    config: PlacementConfig { max_load_per_core: Some(64.0), ..Default::default() },
                    folders,
                    allowed: Default::default(),
                    repo: SourceRepo { vcs_type: VcsType::Git, ..core.repos[0].clone() },
                    agent: AgentKind::Claude,
                    systems: std::collections::HashMap::from([(
                        "box".to_owned(),
                        (identity, HostOs::Windows),
                    )]),
                    own: Vec::new(),
                    made_clones: core.made_clones.clone(),
                })
            });
            hosts.place(&[HostOs::Windows]).map(drop)
        };
        let native = |code: i32, said: &'static str| {
            let windows = tempest_hc::windows::WindowsMachine {
                arch: "x86_64".into(),
                home: "C:/Users/me".into(),
                git_root: Some("C:/Program Files/Git".into()),
            };
            host.client.remember_windows("box", windows).unwrap();
            place("powershell.exe", code, said)
        };
        assert_eq!(native(0, "C:\\agents\\claude.exe\n"), Ok(()));
        assert_eq!(native(3, ""), Err("Claude is not installed on box".to_owned()));
        let why = native(4, "C:\\npm\\claude.cmd\n").unwrap_err();
        assert!(why.contains("on box as C:\\npm\\claude.cmd,"), "{why}");
        let why = native(1, "").unwrap_err();
        assert!(why.contains("did not say whether Claude is installed"), "{why}");

        // One with a shell of its own (Cygwin) has its agents started by it.
        // Git's shell cannot be started on this one, so running something there
        // finds out that it is no longer the other kind.
        let ran = host.client.exec(Some("box"), ":", None, windows_agent::WITHIN).unwrap();
        assert!(ran.succeeded() && host.client.known_windows("box").is_none());
        assert_eq!(place("/bin/sh", 0, ""), Ok(()));
        let missing = place("/bin/sh", hosts::NO_HOST_AGENT, "");
        assert_eq!(missing, Err("Claude is not installed on box".to_owned()));
    }

    #[gpui_kit::test]
    fn a_ticket_gives_way_to_a_worktree_made_while_its_host_was_at_work(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("tx", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        let fake = Arc::new(fake);
        let (manager, paths) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                (core.manager.clone().unwrap(), core.paths.clone())
            })
        });
        let far = |name: &str| Path::new(&home).join(name);

        // Git there takes its time over each checkout, in a new clone and in
        // a new worktree, for as long as `slow` exists.
        let (slow, waiting) = (far("slow"), far("waiting"));
        let hook = far("template/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let script = format!(
            "#!/bin/sh\nn=0\nwhile [ -e '{}' ] && [ $n -lt 200 ]; do\n  touch '{}'\n  \
             n=$((n + 1))\n  sleep 0.1\ndone\n",
            slow.display(),
            waiting.display()
        );
        std::fs::write(&hook, script).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&hook, mode).unwrap();
        let mut config = std::fs::read_to_string(far(".gitconfig")).unwrap();
        config.push_str(&format!("[init]\n\ttemplateDir = {}\n", far("template").display()));
        std::fs::write(far(".gitconfig"), config).unwrap();
        // Preparing a worktree there notes which tickets had theirs by then.
        let noted = far("noted");
        let settings = tempest_core::config::RepoSettings {
            prepare_script: format!(
                "case \"$(pwd)\" in '{home}'/*) cp '{}' '{}';; esac",
                paths.issue_links_file().display(),
                noted.display()
            ),
            ..Default::default()
        };
        manager.lock().save_repo_settings(&repo.path, &settings).unwrap();

        // Someone makes a worktree from an issue while git there is at it, and
        // `meanwhile` happens. On a thread of its own: the test's runs the poll.
        let by_hand_while = |id: &str, meanwhile: Box<dyn FnOnce() + Send>| {
            std::fs::write(&slow, "").unwrap();
            let (manager, repo_id, issue) =
                (manager.clone(), repo.id.clone(), ticket(id, &format!("by-hand/{id}")));
            let (slow, waiting) = (slow.clone(), waiting.clone());
            std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                while !waiting.exists() {
                    assert!(std::time::Instant::now() < deadline, "git there never began");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                meanwhile();
                let made = manager.lock().create_worktree_from_issue(&repo_id, None, None, &issue);
                std::fs::remove_file(slow).unwrap();
                made.unwrap().worktree
            })
        };
        let by_hand = |id: &str| by_hand_while(id, Box::new(|| {}));
        let clone = far("tempest/repos/app");
        let there = |args: &[&str]| -> Vec<String> {
            let out = std::process::Command::new("git").args(args).current_dir(&clone).output();
            String::from_utf8(out.unwrap().stdout).unwrap().lines().map(str::to_owned).collect()
        };
        let nothing_is_left_there = || {
            assert_eq!(there(&["worktree", "list"]).len(), 1, "only the clone itself");
            assert_eq!(there(&["branch", "--list"]).len(), 1, "only the default branch");
            assert!(!noted.exists(), "nothing was prepared");
        };
        let linked =
            || -> Vec<String> { IssueLinkStore::load(&paths).all().keys().cloned().collect() };

        // 1. During the clone, another ticket takes the last place.
        add_issue(&fake, "TEM-1", "Fix it", &["linux"]);
        let other = by_hand("TEM-2");
        assert_eq!(poll(&view, &repo, 1, cx), None);
        let other = other.join().unwrap();
        assert_eq!(state(&fake, "TEM-1"), "Todo");
        assert_eq!(fake.attachment_claim_id("TEM-1"), None);
        assert_eq!(linked(), [other.path.as_str()]);
        nothing_is_left_there();
        //    The clone stays, and is Tempest's.
        wait_for_made_clone(&paths, &clone.display().to_string(), cx);

        // 2. While the worktree is made, the same ticket is begun by hand:
        //    it stays claimed, for that worktree.
        manager.lock().archive_worktree(&other.id, true).unwrap();
        std::fs::remove_file(&waiting).unwrap();
        let same = by_hand("TEM-1");
        assert_eq!(poll(&view, &repo, 2, cx), None);
        let same = same.join().unwrap();
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        assert_eq!(linked(), [same.path.as_str()]);
        nothing_is_left_there();
        manager.lock().archive_worktree(&same.id, true).unwrap();

        // 3. Another ticket takes the last place again, the branch made there
        //    cannot be deleted, and the tracker does not take the ticket back.
        //    Both are told as one ticket's.
        std::fs::remove_file(&waiting).unwrap();
        add_issue(&fake, "TEM-6", "Fix it", &["linux"]);
        let lock = clone.join(".git/refs/heads/me/tem-6.lock");
        let other = by_hand_while("TEM-7", {
            let (fake, lock) = (fake.clone(), lock.clone());
            Box::new(move || {
                std::fs::write(lock, "").unwrap();
                fake.set_update_error(Some("Denied"));
            })
        });
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let other = other.join().unwrap();
        let error = error.expect("it failed");
        let branch = "TEM-6: The branch made for it on box could not be deleted: ";
        assert!(error.starts_with(branch), "{error}");
        let given_back = "\n    Repository reached its concurrent ticket limit before worktree \
                          creation (rollback incomplete: could not restore previous Linear status: \
                          Linear: Denied; ticket may still be In Progress in Linear)";
        assert!(error.ends_with(given_back), "{error}");
        view.read_with(cx, |app, cx| {
            let skipped = &app.core.read(cx).linear_auto.status[&repo.path].skipped;
            assert_eq!(skipped.len(), 1, "{skipped:?}");
        });
        fake.set_update_error(None);
        std::fs::remove_file(lock).unwrap();
        manager.lock().archive_worktree(&other.id, true).unwrap();

        // 4. A worktree or a branch that cannot be removed again is told of.
        let hosts = view.update(cx, |app, cx| {
            app.core
                .update(cx, |core, _| core.ticket_hosts(&repo, manager.clone(), AgentKind::Claude))
        });
        let left_by = |id: &str, hold: &dyn Fn(&str)| {
            let place = hosts.place(&[HostOs::Linux]).unwrap_or_else(|why| panic!("{why}"));
            let issue = ticket(id, &format!("me/{id}"));
            let in_the_way = |_: &[_]| {
                let listed = there(&["worktree", "list", "--porcelain"]);
                let made = listed.iter().rev().find_map(|line| line.strip_prefix("worktree "));
                hold(made.unwrap());
                Some(made.unwrap().to_owned())
            };
            match hosts.make(place, &[HostOs::Linux], &issue, in_the_way) {
                Err(NotMade::InTheWay { what, left }) => (what, left.expect("something is left")),
                _ => panic!("it is not kept, nor given up for another reason"),
            }
        };
        let (_, left) = left_by("TEM-3", &|_| {
            std::fs::write(clone.join(".git/refs/heads/me/TEM-3.lock"), "").unwrap();
        });
        assert!(left.starts_with("The branch made for it on box could not be deleted: "), "{left}");
        let (folder, left) = left_by("TEM-5", &|made| git(&clone, &["worktree", "lock", made]));
        let expected = format!("made for it at ssh://box{folder} could not be removed: ");
        assert!(left.contains(&expected), "{left}");
        assert_eq!(linked(), [""; 0]);

        // 5. With nothing in the way the next ticket goes there, its place
        //    taken before its worktree is prepared.
        add_issue(&fake, "TEM-4", "Fix it", &["linux"]);
        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert_eq!(state(&fake, "TEM-4"), "In Progress");
        let [path] = &linked()[..] else { panic!("one worktree") };
        assert!(path.starts_with("ssh://box"), "{path}");
        assert!(std::fs::read_to_string(&noted).unwrap().contains(path));
    }

    /// The host stops answering for its repository just as a ticket's worktree
    /// is there: the ticket keeps that one, and gets no second.
    #[gpui_kit::test]
    fn a_ticket_keeps_its_worktree_when_the_host_cannot_list_it(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("tl", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.host_folders.set_takes_work("box", true));
        });
        // The last thing git does for a new worktree there is to run this,
        // after which it can no longer read the clone's settings.
        let far = |name: &str| Path::new(&home).join(name);
        let hook = far("template/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let script = "#!/bin/sh\ncase \"$(pwd)\" in\n*/tempest/worktrees/*) \
                      echo '[broken' >> \"$(git rev-parse --git-common-dir)/config\";;\nesac\n";
        std::fs::write(&hook, script).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&hook, mode).unwrap();
        let mut config = std::fs::read_to_string(far(".gitconfig")).unwrap();
        config.push_str(&format!("[init]\n\ttemplateDir = {}\n", far("template").display()));
        std::fs::write(far(".gitconfig"), config).unwrap();

        add_issue(&fake, "TEM-1", "Fix it", &["linux"]);
        assert_eq!(poll(&view, &repo, 2, cx), None);
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        let made = || -> Vec<String> {
            let folder = std::fs::read_dir(far("tempest/worktrees/repos-app")).unwrap();
            folder.map(|entry| entry.unwrap().path().display().to_string()).collect()
        };
        let [folder] = &made()[..] else { panic!("one worktree: {:?}", made()) };
        let path = format!("ssh://box{folder}");
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let kept = core.host_folders.find(&path).expect("it is in the sidebar");
            assert_eq!(kept.branch, None, "nobody could look which it has out");
            assert!(core.issue_links.contains_key(&path), "it is the ticket's");
            let told = core.notice.as_deref().unwrap_or_default();
            assert_eq!(told.matches("could not list its worktrees").count(), 1, "{told}");
        });

        // Once git there can read them again, the next poll makes no other.
        let config = far("tempest/repos/app/.git/config");
        let broken = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, broken.replace("[broken\n", "")).unwrap();
        assert_eq!(poll(&view, &repo, 2, cx), None);
        assert_eq!(made(), [folder.as_str()]);

        // Another can be listed once it is made, but no more once the prepare
        // script has checked out a branch of its own: the one it was made on is
        // not shown, nor offered to be deleted with it.
        std::fs::remove_file(far("tempest/repos/app/.git/hooks/post-checkout")).unwrap();
        let settings = tempest_core::config::RepoSettings {
            prepare_script: "git switch -q -c elsewhere && \
                             echo '[broken' >> \"$(git rev-parse --git-common-dir)/config\""
                .to_owned(),
            ..Default::default()
        };
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.placement.as_mut().unwrap().max_working_agents = Some(2);
                let manager = core.manager.clone().unwrap();
                manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
            })
        });
        add_issue(&fake, "TEM-2", "Fix that", &["linux"]);
        assert_eq!(poll(&view, &repo, 3, cx), None);
        assert_eq!(state(&fake, "TEM-2"), "In Progress");
        let second = made().into_iter().find(|made| made != folder).expect("it has one too");
        let head = std::fs::read_to_string(
            far("tempest/repos/app/.git/worktrees")
                .join(Path::new(&second).file_name().unwrap())
                .join("HEAD"),
        );
        assert_eq!(head.unwrap().trim(), "ref: refs/heads/elsewhere");
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let kept = core.host_folders.find(&format!("ssh://box{second}"));
            assert_eq!(kept.expect("it is in the sidebar").branch, None);
            let told = core.notice.as_deref().unwrap_or_default();
            assert!(told.contains("is not shown for now, as box could not list"), "{told}");
        });
    }

    #[gpui_kit::test]
    fn a_ticket_goes_to_another_host_when_a_known_clone_became_a_worktree(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("tw", &scratch, &view, cx) else {
            return;
        };
        let _other = host.add_machine("vps");
        let (_fake, repo) = connect(&view, cx);
        let hosts = |taking_work: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.config.placement.as_mut().unwrap().max_working_agents = Some(2);
                    core.machines = host.client.machines().unwrap();
                    core.pretend_linux("vps", &home);
                    core.host_folders.set_takes_work(taking_work, true);
                    core.ticket_hosts(&repo, core.manager.clone().unwrap(), AgentKind::Claude)
                })
            })
        };
        // Where the clone on `box` was, there is now a worktree of another
        // checkout of the same remote.
        let clone = format!("{home}/code/app");
        let elsewhere = format!("{home}/code/elsewhere");
        let remote = scratch.repo.parent().unwrap().join("remote.git").display().to_string();
        git(&scratch.repo, &["clone", "-q", &remote, &elsewhere]);
        git(Path::new(&elsewhere), &["worktree", "add", "-q", "-b", "other", &clone]);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let known = json!({
                    "machine": "box", "path": clone, "name": "app",
                    "localRepo": repo.path, "origin": "git@example.test:team/app.git",
                });
                core.host_folders.add_repo(serde_json::from_value(known).unwrap());
            })
        });

        // With one of the two places on `vps` held, `box` has more room and
        // is chosen first.
        let linux = [HostOs::Linux];
        let _held = hosts("vps", cx).place(&linux).unwrap_or_else(|why| panic!("{why}"));
        let issue = ticket("TEM-1", "me/task");
        let no_clone = format!("box: {clone} is not a Git repository's main checkout");

        // 1. What git says on further lines cannot be taken for another
        //    host's error.
        let away = format!("{remote}-away");
        std::fs::rename(&remote, &away).unwrap();
        let this_poll = hosts("box", cx);
        let place = this_poll.place(&linux).unwrap_or_else(|why| panic!("{why}"));
        let why = make_on_linux(&this_poll, place, &issue).err().expect("no worktree");
        let lines: Vec<&str> = why.lines().collect();
        assert_eq!(lines[0], no_clone);
        assert!(lines[1].starts_with("vps: Cloning "), "{why}");
        assert!(lines.len() > 2 && lines[2..].iter().all(|line| line.starts_with("    ")), "{why}");
        std::fs::rename(&away, &remote).unwrap();

        // 2. Where neither can provide the repository, or `vps` can and then
        //    cannot make the worktree, what is wrong with each is said.
        for blocked in ["tempest/repos/app", "tempest/worktrees"] {
            let file = Path::new(&home).join(blocked);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "").unwrap();
            let hosts = hosts("box", cx);
            let place = hosts.place(&linux).unwrap_or_else(|why| panic!("{why}"));
            let why = make_on_linux(&hosts, place, &issue).err().expect("no worktree");
            let (first, second) = why.split_once('\n').unwrap_or_else(|| panic!("{why}"));
            assert_eq!(first, no_clone);
            assert!(second.starts_with("vps: ") && second.contains(blocked), "{why}");
            std::fs::remove_file(&file).unwrap();
        }

        // 3. What is wrong with `box` is said as well when something else
        //    takes the ticket's place while `vps` is at work, and what was
        //    made there cannot all be removed again.
        let this_poll = hosts("box", cx);
        let place = this_poll.place(&linux).unwrap_or_else(|why| panic!("{why}"));
        let in_the_way = |_: &[_]| {
            let lock = format!("{home}/tempest/repos/app/.git/refs/heads/me/other.lock");
            std::fs::write(lock, "").unwrap();
            Some(())
        };
        let left = match this_poll.make(place, &linux, &ticket("TEM-2", "me/other"), in_the_way) {
            Err(NotMade::InTheWay { left, .. }) => left.expect("the branch is left"),
            _ => panic!("it is not kept, nor given up for another reason"),
        };
        let (first, second) = left.split_once('\n').unwrap_or_else(|| panic!("{left}"));
        assert_eq!(first, no_clone);
        assert!(second.starts_with("The branch made for it on vps could not be deleted"), "{left}");

        // 4. With nothing in the way there, it is made on `vps`.
        let hosts = hosts("box", cx);
        let place = hosts.place(&linux).unwrap_or_else(|why| panic!("{why}"));
        let made = make_on_linux(&hosts, place, &issue).unwrap_or_else(|why| panic!("{why}"));
        assert!(made.path.starts_with("ssh://vps/"), "{}", made.path);
        assert_eq!(made.kept.repo.path, format!("{home}/tempest/repos/app"));
        // `box` was tried, and is not again in this poll.
        let why = hosts.place(&linux).err().expect("no room for another");
        assert!(why.contains("vps is busy") && !why.contains("box"), "{why}");
    }

    #[gpui_kit::test]
    fn a_ticket_goes_to_another_host_when_a_known_clone_was_replaced(cx: &mut TestAppContext) {
        use crate::app_view::ticket_hosts::on_record;

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("tr", &scratch, &view, cx) else {
            return;
        };
        let _other = host.add_machine("vps");
        let (_fake, repo) = connect(&view, cx);
        let hosts = |taking_work: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.config.placement.as_mut().unwrap().max_working_agents = Some(2);
                    core.machines = host.client.machines().unwrap();
                    core.pretend_linux("vps", &home);
                    core.host_folders.set_takes_work(taking_work, true);
                    core.ticket_hosts(&repo, core.manager.clone().unwrap(), AgentKind::Claude)
                })
            })
        };
        let clone = format!("{home}/srv/app");
        let remote = scratch.repo.parent().unwrap().join("remote.git").display().to_string();
        git(&scratch.repo, &["clone", "-q", &remote, &clone]);
        let set_remote = |url: &str| git(Path::new(&clone), &["remote", "set-url", "origin", url]);
        let (own, other) = ("git@example.test:team/app.git", "git@example.test:team/other.git");
        // What is known of the clone: whether the sidebar links it to the
        // repository, and the remote it had.
        let know = |linked: bool, had: Option<&str>, cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    let known = json!({
                        "machine": "box", "path": clone, "name": "app",
                        "localRepo": linked.then_some(&repo.path), "remoteId": had.and_then(on_record),
                    });
                    core.host_folders.repos.clear();
                    core.host_folders.add_repo(serde_json::from_value(known).unwrap());
                })
            });
        };
        // With one of the two places on `vps` held, `box` has more room and
        // is chosen first.
        let linux = [HostOs::Linux];
        let _held = hosts("vps", cx).place(&linux).unwrap_or_else(|why| panic!("{why}"));
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let made = std::cell::Cell::new(0);
        let make = |cx: &mut gpui_kit::VisualTestContext| {
            let hosts = hosts("box", cx);
            let place = hosts.place(&linux).unwrap_or_else(|why| panic!("{why}"));
            made.set(made.get() + 1);
            let id = format!("TEM-{}", made.get());
            let made = make_on_linux(&hosts, place, &ticket(&id, &format!("me/{id}")));
            if let Ok(made) = &made {
                tempest_core::placement::release_worktree(&paths, &made.path);
            }
            made
        };
        let there = || {
            let out = std::process::Command::new("git")
                .args(["for-each-ref", "--format=%(refname:short)", "refs/heads/me"])
                .current_dir(&clone)
                .output();
            String::from_utf8(out.unwrap().stdout).unwrap()
        };

        // 1. Another repository was cloned there since: the ticket goes to
        //    the other host, and nothing is made in that repository. A path
        //    there names a repository as well as an address does.
        let mirrors = ["/srv/mirrors/app.git", "/srv/mirrors/other.git"];
        for (linked, had, now) in
            [(true, own, other), (false, own, other), (true, mirrors[0], mirrors[1])]
        {
            set_remote(now);
            know(linked, Some(had), cx);
            let made = make(cx).unwrap_or_else(|why| panic!("{why}"));
            assert!(made.path.starts_with("ssh://vps/"), "{linked}, {had}, {now}: {}", made.path);
            assert_eq!(there(), "");
        }

        // 2. Where no other host can take it, what is wrong is said, without
        //    the address: it can have a token in it.
        let blocked = Path::new(&home).join("tempest/repos/app");
        let away = Path::new(&home).join("away");
        std::fs::rename(&blocked, &away).unwrap();
        std::fs::write(&blocked, "").unwrap();
        know(true, Some(own), cx);
        let mut refusal = |remote: Option<&str>| {
            match remote {
                Some(url) => set_remote(url),
                None => git(Path::new(&clone), &["remote", "remove", "origin"]),
            }
            let why = make(cx).err().expect("no worktree");
            why.lines().next().unwrap().to_owned()
        };
        assert_eq!(
            refusal(Some("https://example.test/t0ken/team/other.git")),
            format!(
                "box: {clone} has another remote than it had, and may be another project now. If \
                 it is still the right clone, choose box in New Worktree and make one worktree \
                 there, and Tempest chooses it again"
            )
        );
        let why = refusal(None);
        assert!(why.starts_with(&format!("box: {clone} no longer has a remote")), "{why}");
        assert_eq!(there(), "");
        git(Path::new(&clone), &["remote", "add", "origin", other]);
        std::fs::remove_file(&blocked).unwrap();
        std::fs::rename(&away, &blocked).unwrap();

        // 3. The clone is used while its remote is the repository's, however
        //    it is written and whatever is on record, or the one it was linked
        //    with. Without one on record, the link is all there is to go by,
        //    and the first ticket puts it there.
        for (now, had) in [
            (own, Some(own)),
            ("https://example.test/team/app", Some(own)),
            (own, Some(other)),
            (other, Some(other)),
            (mirrors[1], Some(mirrors[1])),
            (other, None),
        ] {
            set_remote(now);
            know(true, had, cx);
            let made = make(cx).unwrap_or_else(|why| panic!("{why}"));
            assert!(made.path.starts_with("ssh://box/"), "{now}, {had:?}: {}", made.path);
            assert_eq!(made.kept.repo.origin, on_record(now));
        }
    }

    #[gpui_kit::test]
    fn a_ticket_uses_a_known_clone_whose_path_goes_through_a_link(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("tx", &scratch, &view, cx) else {
            return;
        };
        let (_fake, repo) = connect(&view, cx);
        // The clone was moved after Tempest came to know it, and a link left
        // in its place.
        let (saved, moved) = (format!("{home}/srv/app"), format!("{home}/data/app"));
        let remote = scratch.repo.parent().unwrap().join("remote.git").display().to_string();
        git(&scratch.repo, &["clone", "-q", &remote, &moved]);
        git(Path::new(&moved), &["remote", "set-url", "origin", "git@example.test:team/app.git"]);
        std::fs::create_dir_all(format!("{home}/srv")).unwrap();
        std::os::unix::fs::symlink(&moved, &saved).unwrap();
        let hosts = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let known = json!({
                    "machine": "box", "path": saved, "name": "app",
                    "localRepo": repo.path, "origin": "git@example.test:team/app.git",
                });
                core.host_folders.add_repo(serde_json::from_value(known).unwrap());
                core.host_folders.set_takes_work("box", true);
                core.ticket_hosts(&repo, core.manager.clone().unwrap(), AgentKind::Claude)
            })
        });
        let place = hosts.place(&[HostOs::Linux]).unwrap_or_else(|why| panic!("{why}"));
        let made = make_on_linux(&hosts, place, &ticket("TEM-1", "me/task"))
            .unwrap_or_else(|why| panic!("{why}"));
        assert_eq!(made.kept.repo.path, saved);
        assert!(!Path::new(&home).join("tempest/repos").exists(), "nothing is cloned for it");

        // Found again after a restart, it is still of the repository known by
        // the saved path, not of a second one by the path git reports.
        let find = || match hosts.find(&made.path, &made.made_from) {
            Ok(super::Found::Kept(kept)) => Ok(kept.repo.path),
            Ok(super::Found::Gone) => panic!("it is there"),
            Ok(super::Found::NotOurs(why)) => panic!("{why}"),
            Err(why) => Err(why),
        };
        assert_eq!(find(), Ok(saved.clone()));
        // While the host cannot say where the saved path leads, that is not
        // taken for its leading elsewhere. With the link gone, it is.
        use std::os::unix::fs::PermissionsExt;
        let mode = |mode| {
            let above = Path::new(&saved).parent().unwrap();
            std::fs::set_permissions(above, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o000);
        let unsure = find();
        mode(0o700);
        let expected = format!("box could not say whether {saved} is there");
        assert_eq!(unsure, Err(expected));
        std::fs::remove_file(&saved).unwrap();
        assert_eq!(find(), Ok(moved));
    }

    #[gpui_kit::test]
    fn a_ticket_found_again_in_a_second_clone_through_a_link_keeps_that_clone(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("ty", &scratch, &view, cx) else {
            return;
        };
        let (_fake, repo) = connect(&view, cx);
        let url = "git@example.test:team/app.git";
        let remote = scratch.repo.parent().unwrap().join("remote.git").display().to_string();
        let clone_at = |path: &str| {
            git(&scratch.repo, &["clone", "-q", &remote, path]);
            git(Path::new(path), &["remote", "set-url", "origin", url]);
        };
        // Two clones of the repository there; the second is kept by a path
        // through a link.
        let first = format!("{home}/srv/first");
        let (second, moved) = (format!("{home}/srv/second"), format!("{home}/data/second"));
        clone_at(&first);
        clone_at(&moved);
        std::os::unix::fs::symlink(&moved, &second).unwrap();
        let known = |path: &str, linked: bool| -> tempest_core::hosts::HostRepo {
            let local_repo = linked.then_some(repo.path.as_str());
            serde_json::from_value(json!({
                "machine": "box", "path": path, "name": "app",
                "localRepo": local_repo, "origin": url,
            }))
            .unwrap()
        };
        let hosts_with = |clones: &[(&str, bool)], cx: &mut gpui_kit::VisualTestContext| {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    for (path, _) in [(first.as_str(), false), (second.as_str(), false)] {
                        core.host_folders.remove_repo("box", path);
                    }
                    for (path, linked) in clones {
                        core.host_folders.add_repo(known(path, *linked));
                    }
                    core.host_folders.set_takes_work("box", true);
                    core.ticket_hosts(&repo, core.manager.clone().unwrap(), AgentKind::Claude)
                })
            })
        };
        // The ticket's worktree is made in the second clone.
        let hosts = hosts_with(&[(&second, true)], cx);
        let place = hosts.place(&[HostOs::Linux]).unwrap_or_else(|why| panic!("{why}"));
        let made = make_on_linux(&hosts, place, &ticket("TEM-1", "me/task"))
            .unwrap_or_else(|why| panic!("{why}"));
        assert_eq!(made.kept.repo.path, second);

        // After a restart the first clone is the one asked about first, but
        // the worktree is still found to be of the second, by its saved path,
        // not of a third repository by the path git reports.
        let find = |hosts: &super::TicketHosts| match hosts.find(&made.path, &made.made_from) {
            Ok(super::Found::Kept(kept)) => Ok(kept.repo.path),
            Ok(super::Found::Gone) => panic!("it is there"),
            Ok(super::Found::NotOurs(why)) => panic!("{why}"),
            Err(why) => Err(why),
        };
        let hosts = hosts_with(&[(&first, true), (&second, true)], cx);
        assert_eq!(find(&hosts), Ok(second.clone()));

        // A clone the host cannot say anything about does not keep it from
        // the one that is it. Without that one, it is asked about again later.
        let locked = format!("{home}/locked");
        let unreadable = format!("{locked}/app");
        std::fs::create_dir_all(&unreadable).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = |mode| {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let hosts = hosts_with(&[(&first, true), (&unreadable, true), (&second, true)], cx);
        mode(0o000);
        let past_it = find(&hosts);
        let hosts = hosts_with(&[(&first, true), (&unreadable, true)], cx);
        let without = find(&hosts);
        mode(0o700);
        assert_eq!(past_it, Ok(second));
        assert_eq!(without, Err(format!("box could not say whether {unreadable} is there")));
    }

    #[gpui_kit::test]
    fn a_ticket_passes_over_a_clone_of_a_repository_with_other_capitals(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("tk", &scratch, &view, cx) else {
            return;
        };
        let (_fake, repo) = connect(&view, cx);
        let remote = scratch.repo.parent().unwrap().join("remote.git").display().to_string();
        let ours = "git@forge.test:team/App.git";
        let clone_of = |name: &str, url: &str| {
            let path = format!("{home}/srv/{name}");
            git(&scratch.repo, &["clone", "-q", &remote, &path]);
            git(Path::new(&path), &["remote", "set-url", "origin", url]);
            path
        };
        let small = clone_of("small", "git@forge.test:team/app.git");
        let big = clone_of("big", ours);
        git(&scratch.repo, &["remote", "set-url", "origin", ours]);
        // Saved before capitals counted: the digest of `forge.test/team/app`.
        let old = "97c5d42e59b2b7ad9877f24e857ad5577bea339651a0a008892525e7d6078b40";
        for (branch, linked_to) in [("me/one", None), ("me/two", Some("/elsewhere"))] {
            let hosts = view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.host_folders.repos = [(&small, linked_to), (&big, None)]
                        .map(|(path, local_repo)| {
                            serde_json::from_value(json!({
                                "machine": "box", "path": path, "name": "app",
                                "localRepo": local_repo, "remoteId": old,
                            }))
                            .unwrap()
                        })
                        .to_vec();
                    // Room for both rounds.
                    core.config.placement.as_mut().unwrap().max_working_agents = Some(5);
                    core.host_folders.set_takes_work("box", true);
                    core.ticket_hosts(&repo, core.manager.clone().unwrap(), AgentKind::Claude)
                })
            });
            let place = hosts.place(&[HostOs::Linux]).unwrap_or_else(|why| panic!("{why}"));
            let made = make_on_linux(&hosts, place, &ticket("TEM-1", branch))
                .unwrap_or_else(|why| panic!("{why}"));
            assert_eq!(made.kept.repo.path, big, "{linked_to:?}");
        }
    }

    #[gpui_kit::test]
    fn a_ticket_waits_for_a_host_that_has_its_agent(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("tv", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.host_folders.set_takes_work("box", true));
        });
        add_issue(&fake, "TEM-1", "Fix it", &["linux"]);
        // Only what the system comes with, whatever the machine that runs
        // the tests has.
        let profiles = [".profile", ".zprofile", ".bash_profile"].map(|name| {
            let file = Path::new(&home).join(name);
            let with_agent = std::fs::read_to_string(&file).unwrap();
            std::fs::write(&file, "PATH=/usr/bin:/bin; export PATH\n").unwrap();
            (file, with_agent)
        });
        assert_eq!(
            poll(&view, &repo, 1, cx).as_deref(),
            Some("TEM-1 is only for Linux: Claude is not installed on box.")
        );
        assert_eq!(state(&fake, "TEM-1"), "Todo");
        assert!(!Path::new(&home).join("tempest/repos").exists(), "nothing is cloned for it");

        // Once it is installed, the next poll finds it.
        for (file, with_agent) in profiles {
            std::fs::write(file, with_agent).unwrap();
        }
        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
    }

    /// Configure local launches in a test with a real herdr-core to use the
    /// stand-in `claude` binary and keep local worktrees inside `scratch`.
    fn use_stub_claude(
        scratch: &crate::app_view::test_support::Scratch,
        home: &str,
        view: &gpui_kit::Entity<AppView>,
        cx: &mut gpui_kit::VisualTestContext,
    ) {
        let wt_root = scratch._dir.path().canonicalize().unwrap().join("worktrees");
        std::fs::create_dir_all(&wt_root).unwrap();
        let claude = format!("{home}/bin/claude");
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.worktree_root = wt_root.display().to_string();
                core.config.claude_path = Some(claude.clone());
                let manager = core.manager.clone().unwrap();
                manager.lock().save_config(core.config.clone()).unwrap();
            });
        });
    }

    #[gpui_kit::test]
    fn a_busy_mac_sends_unlabelled_and_multi_system_tickets_to_a_host_with_room(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("bm", &scratch, &view, cx) else {
            return;
        };
        let _vps = host.add_machine("vps");
        let (fake, repo) = connect(&view, cx);
        use_stub_claude(&scratch, &home, &view, cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.machines = host.client.machines().unwrap();
                core.pretend_local("box", &home);
                core.pretend_linux("vps", &home);
                assert_eq!(core.ticket_label_of("box"), None);
                assert_eq!(core.ticket_label_of("vps"), Some("linux"));
                core.host_folders.set_takes_work("box", true);
                core.host_folders.set_takes_work("vps", true);
            });
        });

        // 1. With room for one working agent on this Mac, two unlabelled
        //    tickets in one poll count each other: the first stays here and
        //    holds a local reservation, so the second goes to the same-system
        //    host (`box`), not to the Linux host (`vps`).
        add_issue(&fake, "TEM-1", "First unlabelled", &[]);
        add_issue(&fake, "TEM-2", "Second unlabelled", &[]);
        assert_eq!(poll(&view, &repo, 2, cx), None);
        assert_eq!([state(&fake, "TEM-1"), state(&fake, "TEM-2")], ["In Progress", "In Progress"]);
        let path_of = |id: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .issue_links
                    .iter()
                    .find(|(_, link)| link.identifier.as_deref() == Some(id))
                    .map(|(path, _)| path.clone())
                    .unwrap_or_else(|| panic!("no worktree linked to {id}"))
            })
        };
        let first = path_of("TEM-1", cx);
        let second = path_of("TEM-2", cx);
        assert!(!super::is_on_host(&first), "first runs here: {first}");
        assert!(second.starts_with("ssh://box/"), "second goes to same-system host: {second}");

        // 2. With both this Mac and `box` at their limit, a ticket labelled
        //    with both this Mac's system and Linux can go to `vps`.
        let local_label = HostOs::local().expect("known local OS").label();
        add_issue(&fake, "TEM-3", "Either macOS or Linux", &[local_label, "linux"]);
        assert_eq!(poll(&view, &repo, 3, cx), None);
        assert_eq!(state(&fake, "TEM-3"), "In Progress");
        let third = path_of("TEM-3", cx);
        assert!(third.starts_with("ssh://vps/"), "labelled ticket goes to Linux host: {third}");
    }

    #[gpui_kit::test]
    fn tickets_only_go_to_the_hosts_their_repository_allows(cx: &mut TestAppContext) {
        use tempest_core::config::{AutomaticHosts, AutomaticHostsMode};
        use tempest_core::placement::{Snapshot, Want, place};

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("ah", &scratch, &view, cx) else {
            return;
        };
        let _vps = host.add_machine("vps");
        let (fake, repo) = connect(&view, cx);
        use_stub_claude(&scratch, &home, &view, cx);
        let paths = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.machines = host.client.machines().unwrap();
                for machine in ["box", "vps"] {
                    core.pretend_local(machine, &home);
                    core.host_folders.set_takes_work(machine, true);
                    let room =
                        PlacementConfig { max_working_agents: Some(9), ..Default::default() };
                    core.host_folders.set_placement(machine, room);
                }
                core.paths.clone()
            })
        });
        let hold = |want: Want| {
            let placed = place(&paths, &Snapshot::default(), &want);
            tempest_control::placement::ReservationGuard::new(&paths, placed.reservation)
        };
        // This Mac is full, and `vps` has less room than `box`.
        let vps = || Want::Host("vps".into());
        let _held = [hold(Want::Here), hold(vps()), hold(vps())];
        let allow = |mode, hosts: &[&str], cx: &mut gpui_kit::VisualTestContext| {
            let hosts = hosts.iter().map(|host| (*host).to_owned()).collect();
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.repo_settings.entry(repo.path.clone()).or_default().automatic_hosts =
                        Some(AutomaticHosts { mode, hosts });
                });
            });
        };
        let path_of = |id: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                let links = &app.core.read(cx).issue_links;
                let mut linked =
                    links.iter().filter(|(_, link)| link.identifier.as_deref() == Some(id));
                linked.next().map(|(path, _)| path.clone())
            })
        };

        // 1. The one selected takes the ticket, though the other has more room
        //    and would without a word of it in the settings.
        add_issue(&fake, "TEM-9", "For any", &[]);
        assert_eq!(poll(&view, &repo, 9, cx), None);
        let path = path_of("TEM-9", cx).expect("picked up");
        assert!(path.starts_with("ssh://box/"), "{path}");
        allow(AutomaticHostsMode::Selected, &["gone", "vps"], cx);
        add_issue(&fake, "TEM-1", "For vps", &[]);
        assert_eq!(poll(&view, &repo, 9, cx), None);
        let path = path_of("TEM-1", cx).expect("picked up");
        assert!(path.starts_with("ssh://vps/"), "{path}");

        // 2. With none that is there, it stays on this Mac, however busy. One
        //    for another system waits, and says why.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.pretend_linux("box", &home));
        });
        allow(AutomaticHostsMode::Selected, &["gone"], cx);
        add_issue(&fake, "TEM-2", "For here", &[]);
        add_issue(&fake, "TEM-3", "For Linux", &["linux"]);
        assert_eq!(
            poll(&view, &repo, 9, cx).as_deref(),
            Some(
                "TEM-3 is only for Linux: no Linux host allowed for this repository (Repository \
                 Settings) is connected and takes new worktrees (Settings → SSH Hosts)."
            )
        );
        let path = path_of("TEM-2", cx).expect("picked up");
        assert!(!super::is_on_host(&path), "{path}");

        // While the one selected is full, what the settings leave out is named,
        // if it would suit the ticket.
        let limit = |machine: &str, agents, cx: &mut gpui_kit::VisualTestContext| {
            let room = PlacementConfig { max_working_agents: Some(agents), ..Default::default() };
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| core.host_folders.set_placement(machine, room));
            });
        };
        limit("vps", 1, cx);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.pretend_linux("vps", &home));
        });
        allow(AutomaticHostsMode::Selected, &["vps"], cx);
        let full = "TEM-3 is only for Linux: vps is busy, or did not answer";
        assert_eq!(
            poll(&view, &repo, 9, cx),
            Some(format!("{full}, and Repository Settings leave out box."))
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.pretend_local("box", &home));
        });
        assert_eq!(poll(&view, &repo, 9, cx), Some(format!("{full}.")), "box is a Mac");
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.pretend_linux("box", &home));
        });

        // 3. So it is with This Mac only.
        allow(AutomaticHostsMode::ThisMac, &[], cx);
        add_issue(&fake, "TEM-4", "For here too", &[]);
        assert_eq!(
            poll(&view, &repo, 9, cx).as_deref(),
            Some(
                "TEM-3 is only for Linux: Repository Settings keep this repository's work on this \
                 Mac."
            )
        );
        let path = path_of("TEM-4", cx).expect("picked up");
        assert!(!super::is_on_host(&path), "{path}");
        assert_eq!((state(&fake, "TEM-3").as_str(), path_of("TEM-3", cx)), ("Todo", None));
        assert_eq!(fake.attachment_claim_id("TEM-3"), None);

        // 4. Once any host may be used, the ticket that waited is taken there.
        allow(AutomaticHostsMode::Any, &[], cx);
        assert_eq!(poll(&view, &repo, 9, cx), None);
        let path = path_of("TEM-3", cx).expect("picked up");
        assert!(path.starts_with("ssh://box/"), "{path}");
    }

    /// Have the host whose home folder is `home` not answer when it is asked what
    /// it runs, until the file returned is removed.
    fn keep_from_saying_what_it_runs(home: &str) -> std::path::PathBuf {
        // Asked for its version, it ends the shell that asks what the host runs.
        let helper = Path::new(home).join(".local/share/tempest/bin/tempest");
        std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
        std::fs::write(&helper, "#!/bin/sh\nkill -9 $(ps -o ppid= -p $PPID)\n").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&helper, mode).unwrap();
        helper
    }

    #[gpui_kit::test]
    fn a_waiting_ticket_names_the_hosts_that_did_not_say_what_they_run(cx: &mut TestAppContext) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("ns", &scratch, &view, cx) else {
            return;
        };
        let _vps = host.add_machine("vps");
        let (fake, repo) = connect(&view, cx);
        let helper = keep_from_saying_what_it_runs(&home);
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.machines = host.client.machines().unwrap();
                core.host_helpers.remove("box");
                core.host_folders.set_takes_work("box", true);
            });
        });
        add_issue(&fake, "TEM-1", "Fix it", &["linux"]);
        assert_eq!(
            poll(&view, &repo, 1, cx).as_deref(),
            Some("TEM-1 is only for Linux: box did not say which operating system it runs.")
        );

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.host_folders.set_takes_work("vps", true));
        });
        assert_eq!(
            poll(&view, &repo, 1, cx).as_deref(),
            Some(
                "TEM-1 is only for Linux: box and vps did not say which operating systems they \
                 run."
            )
        );
        assert_eq!(state(&fake, "TEM-1"), "Todo");

        // They answer, and run what this machine does.
        std::fs::remove_file(&helper).unwrap();
        assert_eq!(
            poll(&view, &repo, 1, cx).as_deref(),
            Some(
                "TEM-1 is only for Linux: no connected Linux host takes new worktrees (Settings → \
                 SSH Hosts)."
            )
        );
    }

    #[gpui_kit::test]
    fn a_ticket_waits_for_a_list_of_the_hosts_that_can_be_read(cx: &mut TestAppContext) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use tempest_hc::Spoilt;

        use crate::app_view::ticket_hosts::{RunnerOn, TicketHostsParts};

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("nl", &scratch, &view, cx) else {
            return;
        };
        keep_from_saying_what_it_runs(&home);
        let (_fake, repo) = connect(&view, cx);
        // The hosts, where herdr-core's first answer to which there are is the first
        // of these and every later one the second, and how often it was asked.
        let hosts_told = |answers: [Option<Spoilt>; 2],
                          mac: &((String, String), HostOs),
                          cx: &mut gpui_kit::VisualTestContext| {
            let asked = Arc::new(AtomicUsize::new(0));
            let counted = asked.clone();
            let socket = host.local_core.spoiling_answers(move |method| {
                let is_list = method == "machine.list";
                is_list
                    .then(|| counted.fetch_add(1, Ordering::Relaxed))
                    .and_then(|before| answers[before.min(1)])
            });
            let client = tempest_hc::HcClient::connect_socket(&socket).unwrap();
            let hosts = view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.host_folders.set_takes_work("box", true);
                    core.host_folders.set_takes_work("far", true);
                    core.host_folders.set_takes_work("mac", true);
                    let runner: RunnerOn = Box::new(|machine| panic!("{machine} is not asked"));
                    TicketHosts::new(TicketHostsParts {
                        core: Some((client, runner)),
                        manager: core.manager.clone().unwrap(),
                        paths: core.paths.clone(),
                        config: Default::default(),
                        folders: core.host_folders.clone(),
                        allowed: Default::default(),
                        repo: repo.clone(),
                        agent: AgentKind::Claude,
                        systems: [("mac".to_owned(), mac.clone())].into(),
                        own: Vec::new(),
                        made_clones: core.made_clones.clone(),
                    })
                })
            });
            (hosts, asked)
        };
        const BOX_UNREAD: Spoilt = Spoilt::Replaced(r#"{"machines":[{"name":"box"}]}"#);
        const NAMELESS: Spoilt = Spoilt::Replaced(r#"{"machines":[{"target":"box"}]}"#);
        const EMPTY_NAME: Spoilt = Spoilt::Replaced(r#"{"machines":[{"name":""}]}"#);
        const EMPTY_NAME_WITH_TARGET: Spoilt =
            Spoilt::Replaced(r#"{"machines":[{"name":"","target":"me@box"}]}"#);
        const BLANK_NAME: Spoilt = Spoilt::Replaced(
            r#"{"machines":[{"name":" ","target":"me@box","state":"connected"}]}"#,
        );
        const VPS_UNREAD: Spoilt = Spoilt::Replaced(r#"{"machines":[{"name":"vps"}]}"#);
        // They can be read, but not whether they are connected.
        const BOX_STATELESS: Spoilt =
            Spoilt::Replaced(r#"{"machines":[{"name":"box","target":"me@box"}]}"#);
        const BOX_IN_A_NEW_STATE: Spoilt = Spoilt::Replaced(
            r#"{"machines":[{"name":"box","target":"me@box","state":"resting"}]}"#,
        );
        const VPS_STATELESS: Spoilt =
            Spoilt::Replaced(r#"{"machines":[{"name":"vps","target":"me@vps"}]}"#);
        const BOX_UNREACHABLE: Spoilt = Spoilt::Replaced(
            r#"{"machines":[{"name":"box","target":"me@box","state":"unreachable"}]}"#,
        );
        const BOX_LISTED_TWICE: Spoilt = Spoilt::Replaced(
            r#"{"machines":[
                {"name":"box","target":"me@box","state":"unreachable"},
                {"name":"box","target":"me@box","state":"connected"}
            ]}"#,
        );
        const NOBODY: Spoilt = Spoilt::Replaced(r#"{"machines":[]}"#);
        const NULL: Spoilt = Spoilt::Replaced(r#"{"machines":null}"#);
        const MAC_AND_BOX_UNREAD: Spoilt = Spoilt::Replaced(
            r#"{"machines":[
                {"name":"mac","target":"me@mac","id":"m1","state":"connected"},
                {"name":"box"}
            ]}"#,
        );
        // One of the two is connected, and then the other.
        const BOX_NOT_FAR: Spoilt = Spoilt::Replaced(
            r#"{"machines":[
                {"name":"box","target":"me@box","state":"connected"},
                {"name":"far","target":"me@far","state":"unreachable"}
            ]}"#,
        );
        const FAR_NOT_BOX: Spoilt = Spoilt::Replaced(
            r#"{"machines":[
                {"name":"box","target":"me@box","state":"unreachable"},
                {"name":"far","target":"me@far","state":"connected"}
            ]}"#,
        );
        const MAC: Spoilt = Spoilt::Replaced(
            r#"{"machines":[{"name":"mac","target":"me@mac","id":"m1","state":"connected"}]}"#,
        );
        const MAC_STATELESS: Spoilt =
            Spoilt::Replaced(r#"{"machines":[{"name":"mac","target":"me@mac","id":"m1"}]}"#);
        const MAC_UNREAD: Spoilt = Spoilt::Replaced(r#"{"machines":[{"name":"mac"}]}"#);
        // The name leads to another machine.
        const MAC_REPLACED: Spoilt = Spoilt::Replaced(
            r#"{"machines":[{"name":"mac","target":"me@mac","id":"m2","state":"connected"}]}"#,
        );
        const MAC_UNREACHABLE: Spoilt = Spoilt::Replaced(
            r#"{"machines":[{"name":"mac","target":"me@mac","id":"m1","state":"unreachable"}]}"#,
        );
        let not_said = "herdr-core did not say which hosts are connected";
        let none_will_do = "no connected Linux host takes new worktrees (Settings → SSH Hosts)";
        let no_system = "box did not say which operating system it runs";
        let mac_no_system = "mac did not say which operating system it runs";
        let mac = (("me@mac".to_owned(), "m1".to_owned()), HostOs::MacOs);
        // Asked for to see which hosts there are, and again once one of them was
        // asked what it runs: what is said last counts.
        for (answers, why) in [
            ([Some(Spoilt::Lost), None], not_said),
            ([None, Some(Spoilt::Lost)], not_said),
            ([Some(Spoilt::Unreadable), None], not_said),
            ([None, Some(Spoilt::Unreadable)], not_said),
            ([Some(NULL), None], not_said),
            ([Some(BOX_UNREAD), None], not_said),
            ([None, Some(BOX_UNREAD)], not_said),
            ([Some(NAMELESS), None], not_said),
            ([Some(EMPTY_NAME), None], not_said),
            ([Some(EMPTY_NAME_WITH_TARGET), None], not_said),
            ([None, Some(EMPTY_NAME_WITH_TARGET)], not_said),
            ([Some(BLANK_NAME), None], not_said),
            ([Some(BOX_STATELESS), None], not_said),
            ([Some(BOX_IN_A_NEW_STATE), None], not_said),
            // Another host can be read, but will not do.
            ([Some(MAC_AND_BOX_UNREAD); 2], not_said),
            // One that is not to take new worktrees is not the one it waits for.
            ([Some(VPS_UNREAD), None], none_will_do),
            ([Some(VPS_STATELESS), None], none_will_do),
            // It is said that this one is not connected.
            ([Some(BOX_UNREACHABLE), None], none_will_do),
            ([Some(NOBODY), None], none_will_do),
            // The second answer is read as the first is. That the host did not say
            // what it runs only matters if it is still said to be connected.
            ([None, None], no_system),
            ([None, Some(BOX_STATELESS)], not_said),
            ([None, Some(BOX_IN_A_NEW_STATE)], not_said),
            ([None, Some(BOX_UNREACHABLE)], none_will_do),
            ([None, Some(NOBODY)], none_will_do),
            ([Some(BOX_LISTED_TWICE); 2], no_system),
            // One that connected meanwhile is asked too.
            (
                [Some(BOX_NOT_FAR), Some(FAR_NOT_BOX)],
                "far did not say which operating system it runs",
            ),
            // One that is known not to run Linux is not the one it waits for.
            ([Some(MAC), Some(MAC_STATELESS)], none_will_do),
            // Another machine of that name may be, and is asked if it is connected.
            ([Some(MAC), Some(MAC_REPLACED)], mac_no_system),
            ([Some(MAC), Some(MAC_UNREAD)], not_said),
        ] {
            let (hosts, asked) = hosts_told(answers, &mac, cx);
            asked.store(0, Ordering::Relaxed);
            let waits = hosts.place(&[HostOs::Linux]).err();
            assert_eq!(waits.as_deref(), Some(why), "{answers:?}");
        }
        // One that would do is not used, or asked for anything more, once it is not
        // said to be connected any more.
        let linux = (mac.0.clone(), HostOs::Linux);
        for (then, why) in [
            (MAC_UNREACHABLE, none_will_do),
            (NOBODY, none_will_do),
            (MAC_STATELESS, not_said),
            (MAC_UNREAD, not_said),
            (MAC_REPLACED, mac_no_system),
            (Spoilt::Lost, not_said),
        ] {
            let (hosts, asked) = hosts_told([Some(MAC), Some(then)], &linux, cx);
            asked.store(0, Ordering::Relaxed);
            let waits = hosts.place(&[HostOs::Linux]).err();
            assert_eq!(waits.as_deref(), Some(why), "{then:?}");
        }

        // Nor is a host taken for removed, and an agent that waits to be started
        // there given up.
        for (answer, is_removed) in [
            (Spoilt::Lost, false),
            (Spoilt::Unreadable, false),
            (BOX_UNREAD, false),
            (NAMELESS, false),
            (EMPTY_NAME, false),
            (EMPTY_NAME_WITH_TARGET, false),
            (BLANK_NAME, false),
            (BOX_STATELESS, false),
            (VPS_UNREAD, true),
            (NOBODY, true),
        ] {
            let (hosts, asked) = hosts_told([Some(answer), None], &mac, cx);
            asked.store(0, Ordering::Relaxed);
            let found = hosts.not_to_start_at("ssh://box/srv/app", &MadeFrom::default());
            let removed = "there is no SSH host called box any more".to_owned();
            assert_eq!(found.ok(), is_removed.then_some(Some(removed)), "{answer:?}");
        }
    }

    #[gpui_kit::test]
    fn a_ticket_goes_to_a_host_that_connected_while_it_was_being_placed(cx: &mut TestAppContext) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use tempest_control::placement::HcRunner;
        use tempest_hc::Spoilt;

        use crate::app_view::ticket_hosts::{RunnerOn, TicketHostsParts};

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, _home)) = linux_host("cw", &scratch, &view, cx) else {
            return;
        };
        let _vps = host.add_machine("vps");
        let (_fake, repo) = connect(&view, cx);
        let machines = host.client.machines().unwrap();
        let linux = |machine: &tempest_hc::Machine| {
            let identity = (machine.target.clone(), machine.id.clone());
            (machine.name.clone(), (identity, HostOs::Linux))
        };
        let systems: std::collections::HashMap<_, _> = machines.iter().map(linux).collect();
        let only_connected = |name: &str| {
            let told = machines.iter().map(|machine| {
                let state = if machine.name == name { "connected" } else { "unreachable" };
                let (name, target, id) = (&machine.name, &machine.target, &machine.id);
                json!({ "name": name, "target": target, "id": id, "state": state })
            });
            let answer = json!({ "machines": told.collect::<Vec<_>>() });
            Spoilt::Replaced(answer.to_string().leak())
        };
        // `box` is connected when herdr-core is first asked, and `vps` from then on.
        let answers = [only_connected("box"), only_connected("vps")];
        let asked = Arc::new(AtomicUsize::new(0));
        let counted = asked.clone();
        let socket = host.local_core.spoiling_answers(move |method| {
            let is_list = method == "machine.list";
            is_list.then(|| answers[counted.fetch_add(1, Ordering::Relaxed).min(1)])
        });
        let client = tempest_hc::HcClient::connect_socket(&socket).unwrap();
        let runs_on = client.clone();
        let runner: RunnerOn = Box::new(move |machine| {
            Box::new(HcRunner { client: runs_on.clone(), machine: machine.to_owned() })
        });
        let hosts = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                core.host_folders.set_takes_work("vps", true);
                TicketHosts::new(TicketHostsParts {
                    core: Some((client, runner)),
                    manager: core.manager.clone().unwrap(),
                    paths: core.paths.clone(),
                    config: core.config.placement.clone().unwrap_or_default(),
                    folders: core.host_folders.clone(),
                    allowed: Default::default(),
                    repo: repo.clone(),
                    agent: AgentKind::Claude,
                    systems,
                    own: Vec::new(),
                    made_clones: core.made_clones.clone(),
                })
            })
        });
        asked.store(0, Ordering::Relaxed);
        let place = hosts.place(&[HostOs::Linux]).unwrap_or_else(|why| panic!("{why}"));
        let issue = ticket("TEM-1", "me/task");
        let made = make_on_linux(&hosts, place, &issue).unwrap_or_else(|why| panic!("{why}"));
        assert!(made.path.starts_with("ssh://vps/"), "{}", made.path);
    }

    #[gpui_kit::test]
    fn a_ticket_checkout_stops_when_the_host_identity_cannot_be_confirmed(cx: &mut TestAppContext) {
        use std::collections::VecDeque;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use parking_lot::Mutex;
        use tempest_control::placement::HcRunner;
        use tempest_hc::Spoilt;

        use crate::app_view::ticket_hosts::{RunnerOn, TicketHostsParts};

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("ci", &scratch, &view, cx) else {
            return;
        };
        let (_fake, repo) = connect(&view, cx);
        let machine = host.client.machines().unwrap().remove(0);
        let box_identity = (machine.target.clone(), machine.id.clone());
        let replaced_id: &'static str = json!({
            "machines": [{
                "name": "box",
                "target": machine.target,
                "id": format!("{}-other", machine.id),
                "state": "connected",
            }]
        })
        .to_string()
        .leak();
        let replaced_target: &'static str = json!({
            "machines": [{
                "name": "box",
                "target": "other@box",
                "id": machine.id,
                "state": "connected",
            }]
        })
        .to_string()
        .leak();
        const NOBODY: Spoilt = Spoilt::Replaced(r#"{"machines":[]}"#);
        const NULL: Spoilt = Spoilt::Replaced(r#"{"machines":null}"#);
        const BOX_UNREAD: Spoilt = Spoilt::Replaced(r#"{"machines":[{"name":"box"}]}"#);
        const NAMELESS: Spoilt = Spoilt::Replaced(r#"{"machines":[{"target":"me@box"}]}"#);
        const EMPTY_NAME: Spoilt = Spoilt::Replaced(r#"{"machines":[{"name":""}]}"#);
        const BLANK_NAME: Spoilt = Spoilt::Replaced(
            r#"{"machines":[{"name":" ","target":"me@box","state":"connected"}]}"#,
        );
        let replaced_box = Spoilt::Replaced(replaced_id);
        let replaced_box_target = Spoilt::Replaced(replaced_target);

        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());
        let issue = ticket("TEM-197", "me/confirm-host");
        let nothing = |_: &[_]| None::<std::convert::Infallible>;

        // During `place`, herdr-core answers normally (passing through). Right
        // before `make`, the scripted `machine.list` answers are armed: the
        // first answer is what `checkout_on` sees, and any subsequent call gets
        // the last entry (simulating herdr-core answering again with the name
        // now pointing at another machine).
        for (checkout_answer, after_answer, expected_error) in [
            (
                Spoilt::Refused,
                Some(replaced_box),
                "box: could not confirm which machine that name leads to",
            ),
            (Spoilt::Lost, None, "box: could not confirm which machine that name leads to"),
            (
                Spoilt::Unreadable,
                Some(replaced_box),
                "box: could not confirm which machine that name leads to",
            ),
            (NULL, Some(replaced_box), "box: could not confirm which machine that name leads to"),
            (
                BOX_UNREAD,
                Some(replaced_box),
                "box: could not confirm which machine that name leads to",
            ),
            (
                NAMELESS,
                Some(replaced_box),
                "box: could not confirm which machine that name leads to",
            ),
            (
                EMPTY_NAME,
                Some(replaced_box),
                "box: could not confirm which machine that name leads to",
            ),
            (
                BLANK_NAME,
                Some(replaced_box),
                "box: could not confirm which machine that name leads to",
            ),
            (NOBODY, Some(replaced_box), "box: that name leads to no machine any more"),
            (replaced_box, Some(replaced_box), "box: that name now leads to another machine"),
            (
                replaced_box_target,
                Some(replaced_box_target),
                "box: that name now leads to another machine",
            ),
        ] {
            let scripted: Arc<Mutex<VecDeque<Option<Spoilt>>>> =
                Arc::new(Mutex::new(VecDeque::new()));
            let scripted_for_socket = scripted.clone();
            let socket = host.local_core.spoiling_answers(move |method| {
                if method != "machine.list" {
                    return None;
                }
                let mut queue = scripted_for_socket.lock();
                match queue.len() {
                    0 => None,
                    1 => queue[0],
                    _ => queue.pop_front().flatten(),
                }
            });
            let client = tempest_hc::HcClient::connect_socket(&socket).unwrap();
            let runs_on = client.clone();
            let forbid_box = Arc::new(AtomicBool::new(false));
            let forbid_in_runner = forbid_box.clone();
            let runner: RunnerOn = Box::new(move |name| {
                assert!(
                    !(name == "box" && forbid_in_runner.load(Ordering::Relaxed)),
                    "checkout ran a command on box after {checkout_answer:?}"
                );
                Box::new(HcRunner { client: runs_on.clone(), machine: name.to_owned() })
            });
            let hosts = view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.host_folders.set_takes_work("box", true);
                    TicketHosts::new(TicketHostsParts {
                        core: Some((client, runner)),
                        manager: core.manager.clone().unwrap(),
                        paths: core.paths.clone(),
                        config: PlacementConfig {
                            max_load_per_core: Some(64.0),
                            ..Default::default()
                        },
                        folders: core.host_folders.clone(),
                        allowed: Default::default(),
                        repo: repo.clone(),
                        agent: AgentKind::Claude,
                        systems: [("box".to_owned(), (box_identity.clone(), HostOs::Linux))].into(),
                        own: Vec::new(),
                        made_clones: core.made_clones.clone(),
                    })
                })
            });
            let place = hosts.place(&[HostOs::Linux]).unwrap_or_else(|why| panic!("{why}"));
            {
                let mut queue = scripted.lock();
                queue.push_back(Some(checkout_answer));
                if let Some(after) = after_answer {
                    queue.push_back(Some(after));
                }
            }
            forbid_box.store(true, Ordering::Relaxed);
            let error = match hosts.make(place, &[HostOs::Linux], &issue, nothing) {
                Err(NotMade::BeforeStart(error)) => error,
                Ok(made) => panic!("checkout succeeded for {checkout_answer:?}: {}", made.path),
                Err(NotMade::Failed(error)) => {
                    panic!("expected BeforeStart for {checkout_answer:?}, got Failed: {error}")
                }
                Err(NotMade::CannotRecord(error)) => {
                    panic!("unexpected CannotRecord for {checkout_answer:?}: {error}")
                }
                Err(NotMade::InTheWay { what, .. }) => match what {},
            };
            assert_eq!(error, expected_error, "for {checkout_answer:?}");
            assert!(
                !Path::new(&home).join("tempest/repos/app").exists(),
                "nothing was cloned for {checkout_answer:?}"
            );
            let snapshot = tempest_core::placement::Snapshot {
                hosts: vec![tempest_core::placement::Candidate {
                    machine: "box".to_owned(),
                    load: Some(Default::default()),
                    limits: PlacementConfig::default().limits(),
                }],
                ..Default::default()
            };
            assert_eq!(
                tempest_core::placement::counted(&paths, &snapshot).hosts[0]
                    .load
                    .as_ref()
                    .map(|load| load.starting),
                Some(0),
                "reservation on box was released for {checkout_answer:?}"
            );
        }

        // When a second host is available, failing to confirm `box` skips it
        // without touching `box` and checks out on `vps` instead.
        let _vps = host.add_machine("vps");
        let machines = host.client.machines().unwrap();
        let vps_machine = machines.iter().find(|m| m.name == "vps").unwrap().clone();
        let box_only: &'static str = json!({
            "machines": [{
                "name": "box",
                "target": machine.target,
                "id": machine.id,
                "state": "connected",
            }]
        })
        .to_string()
        .leak();
        let box_replaced_and_vps: &'static str = json!({
            "machines": [
                {
                    "name": "box",
                    "target": machine.target,
                    "id": format!("{}-other", machine.id),
                    "state": "connected",
                },
                {
                    "name": "vps",
                    "target": vps_machine.target,
                    "id": vps_machine.id,
                    "state": "connected",
                },
            ]
        })
        .to_string()
        .leak();
        let systems: std::collections::HashMap<_, _> = machines
            .iter()
            .map(|m| (m.name.clone(), ((m.target.clone(), m.id.clone()), HostOs::Linux)))
            .collect();
        for first_checkout_answer in [Spoilt::Refused, NOBODY, replaced_box] {
            let scripted = Arc::new(Mutex::new(VecDeque::from([Some(Spoilt::Replaced(box_only))])));
            let scripted_for_socket = scripted.clone();
            let socket = host.local_core.spoiling_answers(move |method| {
                if method != "machine.list" {
                    return None;
                }
                let mut queue = scripted_for_socket.lock();
                match queue.len() {
                    0 => None,
                    1 => queue[0],
                    _ => queue.pop_front().flatten(),
                }
            });
            let client = tempest_hc::HcClient::connect_socket(&socket).unwrap();
            let runs_on = client.clone();
            let forbid_box = Arc::new(AtomicBool::new(false));
            let forbid_in_runner = forbid_box.clone();
            let runner: RunnerOn = Box::new(move |name| {
                assert!(
                    !(name == "box" && forbid_in_runner.load(Ordering::Relaxed)),
                    "box was touched during fallback after {first_checkout_answer:?}"
                );
                Box::new(HcRunner { client: runs_on.clone(), machine: name.to_owned() })
            });
            let hosts = view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.host_folders.set_takes_work("box", true);
                    core.host_folders.set_takes_work("vps", true);
                    TicketHosts::new(TicketHostsParts {
                        core: Some((client, runner)),
                        manager: core.manager.clone().unwrap(),
                        paths: core.paths.clone(),
                        config: PlacementConfig {
                            max_load_per_core: Some(64.0),
                            ..Default::default()
                        },
                        folders: core.host_folders.clone(),
                        allowed: Default::default(),
                        repo: repo.clone(),
                        agent: AgentKind::Claude,
                        systems: systems.clone(),
                        own: Vec::new(),
                        made_clones: core.made_clones.clone(),
                    })
                })
            });
            let place = hosts.place(&[HostOs::Linux]).unwrap_or_else(|why| panic!("{why}"));
            {
                let mut queue = scripted.lock();
                queue.clear();
                queue.push_back(Some(first_checkout_answer));
                queue.push_back(Some(Spoilt::Replaced(box_replaced_and_vps)));
            }
            forbid_box.store(true, Ordering::Relaxed);
            let made = make_on_linux(&hosts, place, &issue).unwrap_or_else(|why| panic!("{why}"));
            assert!(made.path.starts_with("ssh://vps/"), "{}", made.path);
            tempest_core::placement::release_worktree(&paths, &made.path);
        }
    }

    #[gpui_kit::test]
    fn a_busy_mac_keeps_an_unlabelled_ticket_here_when_no_same_system_host_has_room(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("bh", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        use_stub_claude(&scratch, &home, &view, cx);
        let paths = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                core.paths.clone()
            })
        });
        // Hold this Mac's single working-agent slot so this Mac is busy.
        let local_busy = tempest_core::placement::place(
            &paths,
            &tempest_core::placement::Snapshot::default(),
            &tempest_core::placement::Want::Here,
        );
        let _local_guard =
            tempest_control::placement::ReservationGuard::new(&paths, local_busy.reservation);

        // 1. Only a host running another system (`box` is Linux): stays here.
        add_issue(&fake, "TEM-1", "Unlabelled with only Linux host", &[]);
        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        let path_of = |id: &str, cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core
                    .read(cx)
                    .issue_links
                    .iter()
                    .find(|(_, link)| link.identifier.as_deref() == Some(id))
                    .map(|(path, _)| path.clone())
                    .unwrap_or_else(|| panic!("no worktree linked to {id}"))
            })
        };
        let first = path_of("TEM-1", cx);
        assert!(!super::is_on_host(&first), "other-OS host is skipped: {first}");

        // 2. A same-system host that is also busy: stays here, never waits.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.pretend_local("box", &home));
        });
        let box_busy = tempest_core::placement::place(
            &paths,
            &tempest_core::placement::Snapshot::default(),
            &tempest_core::placement::Want::Host("box".into()),
        );
        let _box_guard =
            tempest_control::placement::ReservationGuard::new(&paths, box_busy.reservation);
        add_issue(&fake, "TEM-2", "Unlabelled with busy same-system host", &[]);
        assert_eq!(poll(&view, &repo, 2, cx), None);
        assert_eq!(state(&fake, "TEM-2"), "In Progress");
        let second = path_of("TEM-2", cx);
        assert!(!super::is_on_host(&second), "busy host falls back to here: {second}");
    }

    #[gpui_kit::test]
    fn a_busy_mac_falls_back_to_here_only_before_host_worktree_creation_begins(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("bf", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        use_stub_claude(&scratch, &home, &view, cx);
        let paths = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.pretend_local("box", &home);
                core.host_folders.set_takes_work("box", true);
                core.paths.clone()
            })
        });
        let local_busy = tempest_core::placement::place(
            &paths,
            &tempest_core::placement::Snapshot::default(),
            &tempest_core::placement::Want::Here,
        );
        let _local_guard =
            tempest_control::placement::ReservationGuard::new(&paths, local_busy.reservation);

        // 1. The host fails in `checkout_on` before making a worktree has
        //    begun (clone target blocked by a file): falls back to here.
        let blocked_clone = Path::new(&home).join("tempest/repos/app");
        std::fs::create_dir_all(blocked_clone.parent().unwrap()).unwrap();
        std::fs::write(&blocked_clone, "").unwrap();
        add_issue(&fake, "TEM-1", "Fails before start", &[]);
        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        view.read_with(cx, |app, cx| {
            let path = app
                .core
                .read(cx)
                .issue_links
                .iter()
                .find(|(_, link)| link.identifier.as_deref() == Some("TEM-1"))
                .map(|(path, _)| path.clone())
                .expect("linked");
            assert!(!super::is_on_host(&path), "fell back to here: {path}");
        });

        // 2. Once `checkout_on` succeeds and `start_worktree` has begun
        //    (worktrees root blocked by a file), it does NOT fall back to
        //    this Mac: the worktree might already exist on the host.
        std::fs::remove_file(&blocked_clone).unwrap();
        let blocked_wts = Path::new(&home).join("tempest/worktrees");
        std::fs::write(&blocked_wts, "").unwrap();
        add_issue(&fake, "TEM-2", "Fails after start", &[]);
        let (error, waiting) = poll_for_error(&view, &repo, 2, cx);
        assert_eq!(waiting, None);
        let error = error.expect("host failure after start is reported");
        assert!(error.contains("box:") && error.contains("tempest/worktrees"), "{error}");
        assert_eq!(state(&fake, "TEM-2"), "Todo");
        view.read_with(cx, |app, cx| {
            assert!(
                app.core
                    .read(cx)
                    .issue_links
                    .values()
                    .all(|link| link.identifier.as_deref() != Some("TEM-2")),
                "no local worktree was made for TEM-2"
            );
        });
    }

    #[gpui_kit::test]
    fn a_free_mac_runs_unlabelled_tickets_here_without_measuring_any_host(cx: &mut TestAppContext) {
        use crate::app_view::ticket_hosts::{
            RunnerOn, TicketHosts, TicketHostsParts, TicketTarget,
        };

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("fm", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        use_stub_claude(&scratch, &home, &view, cx);

        // Mark any login-shell probe on `box` so we can detect if it ran.
        let probed = Path::new(&home).join("probed");
        for profile in [".profile", ".zprofile", ".bash_profile"] {
            let file = Path::new(&home).join(profile);
            let existing = std::fs::read_to_string(&file).unwrap();
            std::fs::write(&file, format!("touch {}\n{existing}", probed.display())).unwrap();
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                // Leave `host_helpers` empty for `box` so probing it would be visible.
                core.host_helpers.remove("box");
                core.host_folders.set_takes_work("box", true);
            });
        });

        // 1. Direct `TicketHosts::place_or_here` with a panicking runner and no
        //    cached host OS: when this Mac is not busy, it chooses Here and
        //    never probes the host.
        let direct = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            let panic_runner: RunnerOn =
                Box::new(|machine| panic!("must not measure host {machine} when Mac is free"));
            TicketHosts::new(TicketHostsParts {
                core: Some((host.client.clone(), panic_runner)),
                manager: core.manager.clone().unwrap(),
                paths: core.paths.clone(),
                config: core.config.placement.clone().unwrap_or_default(),
                folders: core.host_folders.clone(),
                allowed: Default::default(),
                repo: repo.clone(),
                agent: AgentKind::Claude,
                systems: std::collections::HashMap::new(),
                own: Vec::new(),
                made_clones: core.made_clones.clone(),
            })
        });
        let chosen = direct.place_or_here(&[]);
        assert!(matches!(chosen, TicketTarget::Here(_)));
        assert!(!direct.touched_host("box"), "no host was probed or measured");
        drop(chosen);

        // 2. End-to-end poll: runs here, and `box` is untouched.
        add_issue(&fake, "TEM-1", "Runs locally while Mac is free", &[]);
        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        view.read_with(cx, |app, cx| {
            let path = app
                .core
                .read(cx)
                .issue_links
                .iter()
                .find(|(_, link)| link.identifier.as_deref() == Some("TEM-1"))
                .map(|(path, _)| path.clone())
                .expect("linked");
            assert!(!super::is_on_host(&path), "ran locally: {path}");
        });
        assert!(!probed.exists(), "host login shell was never invoked");
        assert!(!Path::new(&home).join("tempest/repos").exists(), "nothing was cloned on host");
    }

    #[test]
    fn a_pending_claim_round_trips_and_leaves_unreadable_files_alone() {
        use crate::app_view::ticket_hosts::{PendingHostClone, PendingWorktree};
        use tempest_core::host_worktrees::RemoteId;

        let dir = tempfile::tempdir().unwrap();
        let paths = super::Paths::new(dir.path().join("config"));
        let secret_url = "https://user:s3cret-token@example.test/team/app.git";
        let fp = tempest_core::host_worktrees::remote_fingerprint(secret_url);
        let origin = RemoteId::of_clone(&tempest_core::host_worktrees::without_sign_in(secret_url));
        let claim = super::PendingLinearClaim {
            claim_id: "claim-1".into(),
            tracker: IssueTracker::Ptrack,
            repo_id: "r1".into(),
            repo_path: "/repo".into(),
            issue_id: "id-1".into(),
            issue_label: "TEM-142".into(),
            issue_url: "https://ptrack.test/issue/TEM-142".into(),
            confirmed: true,
            moved: true,
            available_status: "Todo".into(),
            in_progress_status: "In Progress".into(),
            previous_state_id: Some("todo".into()),
            claim_attachment_id: Some("att-1".into()),
            ticket_settled: false,
            clones: vec![PendingHostClone {
                machine: "box".into(),
                machine_target: "box.test".into(),
                machine_id: "m1".into(),
                path: "/home/me/tempest/repos/app".into(),
                remote_fingerprint: fp.clone(),
                origin: origin.clone(),
                managed: true,
            }],
            worktree: Some(PendingWorktree {
                path: "ssh://box/home/me/tempest/worktrees/app/tem-142".into(),
                branch: "me/tem-142".into(),
                branch_at: Some("0123456789abcdef0123456789abcdef01234567".into()),
                host_repo: Some("/home/me/tempest/repos/app".into()),
                machine_target: Some("box.test".into()),
                machine_id: Some("m1".into()),
                made_from: MadeFrom {
                    remote: Some(fp),
                    commit: None,
                    new_clone: Some("/home/me/tempest/repos/app".into()),
                },
            }),
        };
        super::record_pending_claim(&paths, &claim).unwrap();
        let raw = std::fs::read_to_string(super::pending_claims_path(&paths)).unwrap();
        assert!(!raw.contains("s3cret-token"), "secrets must never be written to disk: {raw}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                std::fs::metadata(super::pending_claims_path(&paths)).unwrap().permissions().mode()
                    & 0o777;
            assert_eq!(mode, 0o600, "pending claims file must be 0600, got {mode:o}");
        }
        assert_eq!(super::load_pending_claims(&paths).get("claim-1"), Some(&claim));

        // Corrupt JSON is not silently wiped or overwritten on an update.
        std::fs::write(super::pending_claims_path(&paths), "{corrupt").unwrap();
        assert!(super::record_pending_claim(&paths, &claim).is_err());
        assert_eq!(
            std::fs::read_to_string(super::pending_claims_path(&paths)).unwrap(),
            "{corrupt"
        );

        // Malformed individual claim entry (missing required `repoId`) or
        // nested malformed `worktree` (missing `branch`) is NOT silently
        // dropped or coerced to null on a subsequent write.
        let mut malformed_entry = claim.to_json();
        malformed_entry.as_object_mut().unwrap().remove("repoId");
        let file_with_malformed = serde_json::json!({ "claim-bad": malformed_entry }).to_string();
        std::fs::write(super::pending_claims_path(&paths), &file_with_malformed).unwrap();
        assert!(super::record_pending_claim(&paths, &claim).is_err());
        assert_eq!(
            std::fs::read_to_string(super::pending_claims_path(&paths)).unwrap(),
            file_with_malformed
        );

        let mut malformed_wt = claim.to_json();
        malformed_wt["worktree"].as_object_mut().unwrap().remove("branch");
        let file_with_malformed_wt = serde_json::json!({ "claim-1": malformed_wt }).to_string();
        std::fs::write(super::pending_claims_path(&paths), &file_with_malformed_wt).unwrap();
        assert!(super::record_pending_claim(&paths, &claim).is_err());
        assert_eq!(
            std::fs::read_to_string(super::pending_claims_path(&paths)).unwrap(),
            file_with_malformed_wt
        );

        // Malformed entry keys must not be echoed in the error message (they could
        // hold arbitrary untrusted text or credentials).
        let secret_key_file =
            r#"{"https://alice:sample-password@git.example/repo":null}"#.to_owned();
        std::fs::write(super::pending_claims_path(&paths), &secret_key_file).unwrap();
        let err = super::record_pending_claim(&paths, &claim).unwrap_err();
        assert!(!err.to_string().contains("sample-password"), "{err}");
        assert!(!err.to_string().contains("git.example"), "{err}");
        assert_eq!(
            std::fs::read_to_string(super::pending_claims_path(&paths)).unwrap(),
            secret_key_file
        );

        // Backward-compatible: an older claim without `branchAt` deserializes with `None`.
        let mut legacy = claim.to_json();
        legacy["worktree"].as_object_mut().unwrap().remove("branchAt");
        let parsed = super::PendingLinearClaim::from_json(&legacy).expect("legacy claim parses");
        assert_eq!(parsed.worktree.as_ref().unwrap().branch_at, None);

        // Removing the file lets new records succeed again, and dropping removes the file.
        std::fs::remove_file(super::pending_claims_path(&paths)).unwrap();
        super::record_pending_claim(&paths, &claim).unwrap();
        super::drop_pending_claim(&paths, "claim-1");
        assert!(!super::pending_claims_path(&paths).exists());
    }

    /// Quitting while a local prepare script runs records the launch first,
    /// re-runs the prepare script on the next run, and refuses to run it if
    /// the worktree folder was replaced.
    #[gpui_kit::test]
    fn a_local_prepare_script_that_was_cut_off_is_run_again_before_the_agent_starts(
        cx: &mut TestAppContext,
    ) {
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let (fake, repo) = connect(&view, cx);
        let (manager, paths) = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            (core.manager.clone().unwrap(), core.paths.clone())
        });
        let launches_file = super::pending_launches_path(&paths);
        let claims_file = super::pending_claims_path(&paths);
        let runs = scratch._dir.path().join("local-runs");
        let noted_launch = scratch._dir.path().join("noted-launch.json");
        let noted_claim_exists = scratch._dir.path().join("claim-existed");
        let set_script = |extra: &str| {
            let prepare_script = format!(
                "echo run >> '{runs}'\ncp '{launches}' '{noted}'\n\
                 [ ! -e '{claims}' ] || touch '{claim_flag}'\n{extra}",
                runs = runs.display(),
                launches = launches_file.display(),
                noted = noted_launch.display(),
                claims = claims_file.display(),
                claim_flag = noted_claim_exists.display(),
            );
            let settings =
                tempest_core::config::RepoSettings { prepare_script, ..Default::default() };
            manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
        };
        let told = |cx: &mut gpui_kit::VisualTestContext| {
            view.read_with(cx, |app, cx| {
                app.core.read(cx).notice.as_deref().unwrap_or_default().to_owned()
            })
        };

        // 1. Local launch is already on record as `unprepared: true` (and the
        //    pending claim is already dropped) while the prepare script runs.
        set_script("");
        add_issue(&fake, "TEM-1", "Fix locally", &[]);
        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\n");
        assert!(!noted_claim_exists.exists(), "pending claim dropped once launch is on record");
        assert!(!launches_file.exists());
        assert!(!claims_file.exists());
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&noted_launch).unwrap()).unwrap();
        let [(wt_path, launch)] = &saved.as_object().unwrap().iter().collect::<Vec<_>>()[..] else {
            panic!("one local launch: {saved}");
        };
        assert_eq!(launch["unprepared"], true);

        // 2. Simulate quitting mid-local-prepare-script: next poll re-runs the
        //    prepare script and tells the user before starting the agent.
        std::fs::write(&launches_file, saved.to_string()).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.first_prompts.clear();
                core.notice.clear();
                core.linear_auto.recovered_on_startup.clear();
            });
        });
        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\nrun\n");
        let notice = told(cx);
        assert!(notice.starts_with("Resumed agent for Linear issue TEM-1 "), "{notice}");
        assert!(
            notice.contains(
                "Tempest had not seen the prepare script finish, so it ran it before starting the agent."
            ),
            "{notice}"
        );
        assert!(!launches_file.exists());

        // 3. If the worktree folder was replaced with a plain directory, the
        //    prepare script is NOT run and the launch is given up.
        let wt_dir = Path::new(wt_path);
        std::fs::remove_dir_all(wt_dir).unwrap();
        std::fs::create_dir_all(wt_dir).unwrap();
        std::fs::write(&launches_file, saved.to_string()).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.linear_auto.recovered_on_startup.clear();
            });
        });
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("given up when replaced");
        assert!(error.contains("Its agent was not started"), "{error}");
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\nrun\n");
        assert!(!launches_file.exists());
    }

    /// Quitting while a host is cloning a ticket's repository or making its
    /// worktree returns the ticket, adopts any finished clone into the sidebar,
    /// and removes any unrecorded worktree (including once an offline host
    /// reconnects).
    #[gpui_kit::test]
    fn quitting_during_host_clone_or_worktree_returns_ticket_and_adopts_clone(
        cx: &mut TestAppContext,
    ) {
        use crate::app_view::ticket_hosts::{PendingHostClone, PendingWorktree};
        use tempest_core::host_worktrees::{self, RemoteId};

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("tc", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        let (manager, paths, box_machine) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                let box_m =
                    core.machines.iter().find(|m| m.name == "box").cloned().expect("box machine");
                (core.manager.clone().unwrap(), core.paths.clone(), box_m)
            })
        });
        let origin_url = manager.lock().origin_url(&repo.path).expect("origin url");
        let fp = host_worktrees::remote_fingerprint(&origin_url);
        let remote_id = RemoteId::of_clone(&host_worktrees::without_sign_in(&origin_url));
        let clone_path = format!("{home}/tempest/repos/app");

        let linear_client =
            view.read_with(cx, |app, cx| app.core.read(cx).trackers.linear.client().clone());
        let claim_ticket = |id: &str, claim_id: &str| match linear_client
            .claim_issue_for_worktree(
                id,
                "Todo",
                Some("In Progress"),
                "old-mac",
                claim_id,
                std::time::Duration::ZERO,
            )
            .unwrap()
        {
            tempest_linear::ClaimOutcome::Claimed {
                issue,
                moved,
                previous_state_id,
                claim_attachment_id,
                ..
            } => (issue, moved, previous_state_id, claim_attachment_id),
            other => panic!("expected claimed, got {other:?}"),
        };

        // 1. Quit while `git clone` was in progress and left no clone behind:
        //    with pickup disabled, `poll_linear_auto` returns the ticket to Todo.
        add_issue(&fake, "TEM-1", "Clone interrupted", &["linux"]);
        let (issue, moved, prev, att) = claim_ticket("TEM-1", "claim-1");
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        let claim = super::PendingLinearClaim {
            claim_id: "claim-1".into(),
            tracker: IssueTracker::Linear,
            repo_id: repo.id.clone(),
            repo_path: repo.path.clone(),
            issue_id: issue.summary.id,
            issue_label: issue.summary.identifier,
            issue_url: issue.summary.url,
            confirmed: true,
            moved,
            available_status: "Todo".into(),
            in_progress_status: "In Progress".into(),
            previous_state_id: prev,
            claim_attachment_id: att,
            ticket_settled: false,
            clones: vec![PendingHostClone {
                machine: "box".into(),
                machine_target: box_machine.target.clone(),
                machine_id: box_machine.id.clone(),
                path: clone_path.clone(),
                remote_fingerprint: fp.clone(),
                origin: remote_id.clone(),
                managed: true,
            }],
            worktree: None,
        };
        super::record_pending_claim(&paths, &claim).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.config.auto_pickup_disabled = Some(true);
                core.linear_auto.settled_claims = None;
                core.poll_linear_auto(cx);
            });
        });
        eventually(cx, "interrupted claim returned even with pickup off", |_| {
            !super::pending_claims_path(&paths).exists() && state(&fake, "TEM-1") == "Todo"
        });
        assert_eq!(fake.attachment_claim_id("TEM-1"), None);

        // 2. Quit AFTER `git clone` finished AND `git worktree add` created an
        //    unrecorded worktree on the host (before `PendingLinearLaunch::record_new`):
        //    next run removes the unrecorded worktree + branch + stale link,
        //    adopts the finished clone into `hosts.json` (`managed == true`)
        //    without listing the deleted worktree, and returns the ticket to Todo!
        std::fs::create_dir_all(Path::new(&home).join("tempest/repos")).unwrap();
        git(Path::new(&home), &["clone", "-q", &repo.path, &clone_path]);
        git(Path::new(&clone_path), &["remote", "set-url", "origin", &origin_url]);
        let wt_folder = format!("{home}/tempest/worktrees/app/tem-1");
        std::fs::create_dir_all(Path::new(&home).join("tempest/worktrees/app")).unwrap();
        git(Path::new(&clone_path), &["worktree", "add", "-q", "-b", "me/tem-1", &wt_folder]);
        let wt_ssh = format!("ssh://box{wt_folder}");
        IssueLinkStore::update(&paths, |links| {
            links.set(&wt_ssh, ticket("TEM-1", "me/tem-1").to_linked());
        })
        .unwrap();
        let (issue, moved, prev, att) = claim_ticket("TEM-1", "claim-2");
        let claim2 = super::PendingLinearClaim {
            claim_id: "claim-2".into(),
            tracker: IssueTracker::Linear,
            repo_id: repo.id.clone(),
            repo_path: repo.path.clone(),
            issue_id: issue.summary.id,
            issue_label: issue.summary.identifier,
            issue_url: issue.summary.url,
            confirmed: true,
            moved,
            available_status: "Todo".into(),
            in_progress_status: "In Progress".into(),
            previous_state_id: prev,
            claim_attachment_id: att,
            ticket_settled: false,
            clones: vec![PendingHostClone {
                machine: "box".into(),
                machine_target: box_machine.target.clone(),
                machine_id: box_machine.id.clone(),
                path: clone_path.clone(),
                remote_fingerprint: fp.clone(),
                origin: remote_id.clone(),
                managed: true,
            }],
            worktree: Some(PendingWorktree {
                path: wt_ssh.clone(),
                branch: "me/tem-1".into(),
                branch_at: None,
                host_repo: Some(clone_path.clone()),
                machine_target: Some(box_machine.target.clone()),
                machine_id: Some(box_machine.id.clone()),
                made_from: MadeFrom {
                    remote: Some(fp.clone()),
                    commit: None,
                    new_clone: Some(clone_path.clone()),
                },
            }),
        };
        super::record_pending_claim(&paths, &claim2).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.host_folders.repos.clear();
                core.host_folders.folders.clear();
                core.linear_auto.settled_claims = None;
                core.poll_linear_auto(cx);
            });
        });
        eventually(cx, "claim settled, worktree removed, clone adopted and saved", |cx| {
            !super::pending_claims_path(&paths).exists()
                && state(&fake, "TEM-1") == "Todo"
                && !Path::new(&wt_folder).exists()
                && view.read_with(cx, |app, cx| {
                    let core = app.core.read(cx);
                    core.linear_auto.settled_claims.is_some()
                        && core.host_folders.repo_at("box", &clone_path).is_some_and(|r| {
                            r.managed && r.local_repo.as_deref() == Some(&repo.path)
                        })
                })
        });
        assert!(IssueLinkStore::load(&paths).get(&wt_ssh).is_none(), "stale link removed");
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.host_folders.find(&wt_ssh).is_none(),
                "deleted unrecorded worktree must not be listed"
            );
            assert!(
                core.host_folders.find(&format!("ssh://box{clone_path}")).is_some(),
                "adopted clone's main checkout is listed in the sidebar"
            );
            let notice = core.notice.as_deref().unwrap_or_default();
            assert!(
                notice.contains("TEM-1")
                    && notice.contains("me/tem-1")
                    && notice.contains("box")
                    && notice.contains("its starting commit was not recorded"),
                "legacy claim without branchAt must report kept branch: {notice:?}"
            );
        });

        // 3. If the host is OFFLINE at restart: the ticket is STILL returned to
        //    Todo right away, while host worktree cleanup stays pending until
        //    the host reconnects.
        let wt2_folder = format!("{home}/tempest/worktrees/app/tem-1-b");
        git(Path::new(&clone_path), &["worktree", "add", "-q", "-b", "me/tem-1-b", &wt2_folder]);
        let wt2_ssh = format!("ssh://box{wt2_folder}");
        let (issue, moved, prev, att) = claim_ticket("TEM-1", "claim-3");
        let claim3 = super::PendingLinearClaim {
            claim_id: "claim-3".into(),
            tracker: IssueTracker::Linear,
            repo_id: repo.id.clone(),
            repo_path: repo.path.clone(),
            issue_id: issue.summary.id,
            issue_label: issue.summary.identifier,
            issue_url: issue.summary.url,
            confirmed: true,
            moved,
            available_status: "Todo".into(),
            in_progress_status: "In Progress".into(),
            previous_state_id: prev,
            claim_attachment_id: att,
            ticket_settled: false,
            clones: Vec::new(),
            worktree: Some(PendingWorktree {
                path: wt2_ssh,
                branch: "me/tem-1-b".into(),
                branch_at: None,
                host_repo: Some(clone_path.clone()),
                machine_target: Some(box_machine.target.clone()),
                machine_id: Some(box_machine.id.clone()),
                made_from: MadeFrom { remote: Some(fp), commit: None, new_clone: None },
            }),
        };
        super::record_pending_claim(&paths, &claim3).unwrap();
        host.reachable(false);
        host.cut();
        eventually(cx, "host disconnects", |_| {
            !host.client.machines().unwrap().iter().any(|m| m.name == "box" && m.is_connected())
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.linear_auto.settled_claims = None;
                core.poll_linear_auto(cx);
            });
        });
        eventually(cx, "ticket returned even while host is offline", |_| {
            state(&fake, "TEM-1") == "Todo"
                && super::load_pending_claims(&paths)
                    .get("claim-3")
                    .is_some_and(|c| c.ticket_settled && c.worktree.is_some())
        });
        assert!(Path::new(&wt2_folder).exists(), "host was offline");

        // Once the host reconnects, the orphaned worktree is removed and the claim clears.
        host.reachable(true);
        eventually(cx, "host reconnects", |_| {
            host.client.machines().unwrap().iter().any(|m| m.name == "box" && m.is_connected())
        });
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.linear_auto.settled_claims = None;
                core.poll_linear_auto(cx);
            });
        });
        eventually(cx, "orphaned worktree cleaned up after reconnect", |_| {
            !super::pending_claims_path(&paths).exists() && !Path::new(&wt2_folder).exists()
        });

        // 3b. A replacement worktree at the recorded host path on a DIFFERENT
        //     branch (with uncommitted edits) must NEVER be forcibly removed.
        let wt_rep_folder = format!("{home}/tempest/worktrees/app/tem-1-rep");
        git(Path::new(&clone_path), &["worktree", "add", "-q", "-b", "hotfix", &wt_rep_folder]);
        std::fs::write(Path::new(&wt_rep_folder).join("edits.txt"), "keep me\n").unwrap();
        let wt_rep_ssh = format!("ssh://box{wt_rep_folder}");
        let claim_rep = super::PendingLinearClaim {
            claim_id: "claim-rep".into(),
            tracker: IssueTracker::Linear,
            repo_id: repo.id.clone(),
            repo_path: repo.path.clone(),
            issue_id: "id-rep".into(),
            issue_label: "TEM-99".into(),
            issue_url: "https://linear.app/acme/issue/TEM-99".into(),
            confirmed: true,
            moved: false,
            available_status: "Todo".into(),
            in_progress_status: "In Progress".into(),
            previous_state_id: None,
            claim_attachment_id: None,
            ticket_settled: true,
            clones: Vec::new(),
            worktree: Some(PendingWorktree {
                path: wt_rep_ssh,
                branch: "me/tem-99".into(),
                branch_at: None,
                host_repo: Some(clone_path.clone()),
                machine_target: Some(box_machine.target.clone()),
                machine_id: Some(box_machine.id.clone()),
                made_from: MadeFrom {
                    remote: Some(host_worktrees::remote_fingerprint(&origin_url)),
                    commit: None,
                    new_clone: None,
                },
            }),
        };
        super::record_pending_claim(&paths, &claim_rep).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.linear_auto.settled_claims = None;
                core.poll_linear_auto(cx);
            });
        });
        eventually(cx, "claim cleared without removing replacement worktree", |_| {
            !super::pending_claims_path(&paths).exists()
        });
        assert!(
            Path::new(&wt_rep_folder).join("edits.txt").exists(),
            "replacement host worktree on another branch must be preserved"
        );

        // 3c. Pending-claim recovery deletes the branch when it still points to
        //     `branch_at`, and preserves the branch when a new commit arrived.
        let wt_same_folder = format!("{home}/tempest/worktrees/app/tem-1-same");
        git(
            Path::new(&clone_path),
            &["worktree", "add", "-q", "-b", "me/tem-1-same", &wt_same_folder],
        );
        let same_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/me/tem-1-same"])
                .current_dir(&clone_path)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let wt_moved_folder = format!("{home}/tempest/worktrees/app/tem-1-moved");
        git(
            Path::new(&clone_path),
            &["worktree", "add", "-q", "-b", "me/tem-1-moved", &wt_moved_folder],
        );
        let before_move = same_oid.clone();
        git(Path::new(&wt_moved_folder), &["commit", "-q", "--allow-empty", "-m", "late commit"]);
        let after_move = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/me/tem-1-moved"])
                .current_dir(&clone_path)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let make_recovery_claim =
            |id: &str, folder: &str, branch: &str, branch_at: &str| super::PendingLinearClaim {
                claim_id: id.into(),
                tracker: IssueTracker::Linear,
                repo_id: repo.id.clone(),
                repo_path: repo.path.clone(),
                issue_id: id.into(),
                issue_label: "TEM-98".into(),
                issue_url: "https://linear.app/acme/issue/TEM-98".into(),
                confirmed: true,
                moved: false,
                available_status: "Todo".into(),
                in_progress_status: "In Progress".into(),
                previous_state_id: None,
                claim_attachment_id: None,
                ticket_settled: true,
                clones: Vec::new(),
                worktree: Some(PendingWorktree {
                    path: format!("ssh://box{folder}"),
                    branch: branch.into(),
                    branch_at: Some(branch_at.into()),
                    host_repo: Some(clone_path.clone()),
                    machine_target: Some(box_machine.target.clone()),
                    machine_id: Some(box_machine.id.clone()),
                    made_from: MadeFrom {
                        remote: Some(host_worktrees::remote_fingerprint(&origin_url)),
                        commit: None,
                        new_clone: None,
                    },
                }),
            };
        super::record_pending_claim(
            &paths,
            &make_recovery_claim("claim-same", &wt_same_folder, "me/tem-1-same", &same_oid),
        )
        .unwrap();
        super::record_pending_claim(
            &paths,
            &make_recovery_claim("claim-moved", &wt_moved_folder, "me/tem-1-moved", &before_move),
        )
        .unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.linear_auto.settled_claims = None;
                core.poll_linear_auto(cx);
            });
        });
        eventually(cx, "both pending claims settled", |cx| {
            !super::pending_claims_path(&paths).exists()
                && !Path::new(&wt_same_folder).exists()
                && !Path::new(&wt_moved_folder).exists()
                && view
                    .read_with(cx, |app, cx| app.core.read(cx).linear_auto.settled_claims.is_some())
        });
        let same_exists = std::process::Command::new("git")
            .args(["show-ref", "--verify", "--quiet", "refs/heads/me/tem-1-same"])
            .current_dir(&clone_path)
            .status()
            .unwrap()
            .success();
        assert!(!same_exists, "unchanged pending branch should be deleted");
        let kept_moved = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/me/tem-1-moved"])
                .current_dir(&clone_path)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        assert_eq!(kept_moved, after_move, "pending branch with new commit must be preserved");
        view.read_with(cx, |app, cx| {
            let notice = app.core.read(cx).notice.as_deref().unwrap_or_default();
            assert!(
                notice.contains("TEM-98")
                    && notice.contains("me/tem-1-moved")
                    && notice.contains("box")
                    && notice.contains(tempest_core::vcs::BRANCH_MOVED_ERROR),
                "startup recovery must surface kept moved branch: {notice:?}"
            );
            assert!(
                !notice.contains("me/tem-1-same"),
                "deleted unchanged branch should not be reported: {notice:?}"
            );
        });

        // 4. With pickup ENABLED, an interrupted claim is returned AND picked
        //    back up in the very same poll.
        let (issue, moved, prev, att) = claim_ticket("TEM-1", "claim-4");
        let claim4 = super::PendingLinearClaim {
            claim_id: "claim-4".into(),
            tracker: IssueTracker::Linear,
            repo_id: repo.id.clone(),
            repo_path: repo.path.clone(),
            issue_id: issue.summary.id,
            issue_label: issue.summary.identifier,
            issue_url: issue.summary.url,
            confirmed: true,
            moved,
            available_status: "Todo".into(),
            in_progress_status: "In Progress".into(),
            previous_state_id: prev,
            claim_attachment_id: att,
            ticket_settled: false,
            clones: Vec::new(),
            worktree: None,
        };
        super::record_pending_claim(&paths, &claim4).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.auto_pickup_disabled = None;
            });
        });
        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert_eq!(state(&fake, "TEM-1"), "In Progress");
        assert!(!super::pending_claims_path(&paths).exists());
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert!(
                core.issue_links
                    .iter()
                    .any(|(p, link)| super::is_on_host(p)
                        && link.identifier.as_deref() == Some("TEM-1")),
                "re-picked up on the host in the same poll"
            );
        });
    }

    /// Keeping a moved branch on an SSH host during ticket rollback (agent
    /// launch failure or unrecordable launch) or poll-time interrupted-claim
    /// recovery surfaces a notice naming the kept branch and why it was kept.
    #[gpui_kit::test]
    fn a_kept_host_branch_is_reported_on_ticket_rollback_and_poll_recovery(
        cx: &mut TestAppContext,
    ) {
        use crate::app_view::ticket_hosts::PendingWorktree;
        use tempest_core::host_worktrees;

        let (scratch, view, cx) = app_on_repo(cx);
        let Some((host, home)) = linux_host("kb", &scratch, &view, cx) else {
            return;
        };
        let (fake, repo) = connect(&view, cx);
        let (manager, paths) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders.set_takes_work("box", true);
                (core.manager.clone().unwrap(), core.paths.clone())
            })
        });
        let far = |name: &str| Path::new(&home).join(name);

        // 1. Prepare script commits on the ticket branch, then configures an
        //    unspawnable agent arg (NUL byte) so agent launch fails while the
        //    worktree and host remain intact: rollback removes the worktree,
        //    keeps the moved branch with its commit, and surfaces a notice.
        add_issue(&fake, "TEM-1", "Fix it", &["linux"]);
        let config_file = paths.config_file();
        let saved_config = std::fs::read(&config_file).ok();
        let settings = tempest_core::config::RepoSettings {
            prepare_script: format!(
                "git commit -q --allow-empty -m 'prepare work' && printf '%s' '{{\"claudeArgs\":[\"\\u0000\"]}}' > '{}'",
                config_file.display()
            ),
            ..Default::default()
        };
        manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("rollback error");
        assert!(
            error.contains("TEM-1: Could not start agent:")
                && error.contains("me/tem-1")
                && error.contains("box")
                && error.contains(tempest_core::vcs::BRANCH_MOVED_ERROR),
            "launch rollback error must report kept branch: {error}"
        );
        view.read_with(cx, |app, cx| {
            let notice = app.core.read(cx).notice.as_deref().unwrap_or_default();
            assert!(
                notice.contains("me/tem-1")
                    && notice.contains("box")
                    && notice.contains(tempest_core::vcs::BRANCH_MOVED_ERROR),
                "launch rollback notice must report kept branch: {notice:?}"
            );
        });
        assert_eq!(state(&fake, "TEM-1"), "Todo");
        let clone = far("tempest/repos/app");
        let subject = String::from_utf8(
            std::process::Command::new("git")
                .args(["log", "-1", "--format=%s", "refs/heads/me/tem-1"])
                .current_dir(&clone)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(subject.trim(), "prepare work", "branch with prepare commit must be preserved");
        // Restore config and clear prepare script for the next scenarios.
        match saved_config {
            Some(bytes) => std::fs::write(&config_file, bytes).unwrap(),
            None => {
                let _ = std::fs::remove_file(&config_file);
            }
        }
        let mode: std::fs::Permissions = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        manager
            .lock()
            .save_repo_settings(&repo.path, &tempest_core::config::RepoSettings::default())
            .unwrap();

        // 2. Unrecordable pending launch rollback (`unrecorded` path): a
        //    post-checkout hook commits on the new worktree's branch before
        //    recording fails, so rollback keeps the branch and reports it.
        let hook = clone.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let hook_script = "#!/bin/sh\ncase \"$(pwd)\" in\n*/tempest/worktrees/*) \
                           git commit -q --allow-empty -m 'hook commit';;\nesac\n";
        std::fs::write(&hook, hook_script).unwrap();
        std::fs::set_permissions(&hook, mode).unwrap();
        block_launches(&paths);
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("unrecordable launch error");
        assert!(
            error.contains("TEM-1: Could not start agent: Tempest could not save the launch")
                && error.contains("me/tem-1-2")
                && error.contains("box")
                && error.contains(tempest_core::vcs::BRANCH_MOVED_ERROR),
            "unrecordable launch rollback must report kept branch: {error}"
        );
        view.read_with(cx, |app, cx| {
            let notice = app.core.read(cx).notice.as_deref().unwrap_or_default();
            assert!(
                notice.contains("me/tem-1-2")
                    && notice.contains("box")
                    && notice.contains(tempest_core::vcs::BRANCH_MOVED_ERROR),
                "unrecordable launch notice must report kept branch: {notice:?}"
            );
        });
        assert_eq!(state(&fake, "TEM-1"), "Todo");
        std::fs::remove_file(&hook).unwrap();
        std::fs::remove_dir_all(super::pending_launches_path(&paths)).unwrap();

        // 3. Poll-time interrupted-claim recovery with pickup enabled: a
        //    pending host worktree whose branch moved is removed, the branch
        //    is preserved, and its kept-branch notice is surfaced alongside
        //    re-picking up the ticket in the same poll.
        let box_machine =
            host.client.machine_list().unwrap().named("box").unwrap().unwrap().clone();
        let wt_folder = far("tempest/worktrees/repos-app/tem-1-recovered").display().to_string();
        git(&clone, &["worktree", "add", "-q", "-b", "me/tem-1-recovered", &wt_folder]);
        let before_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/me/tem-1-recovered"])
                .current_dir(&clone)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        git(Path::new(&wt_folder), &["commit", "-q", "--allow-empty", "-m", "recovered work"]);
        let after_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/me/tem-1-recovered"])
                .current_dir(&clone)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let origin_url = manager.lock().origin_url(&repo.path).unwrap();
        let claim = super::PendingLinearClaim {
            claim_id: "claim-poll-moved".into(),
            tracker: IssueTracker::Linear,
            repo_id: repo.id.clone(),
            repo_path: repo.path.clone(),
            issue_id: "claim-poll-moved".into(),
            issue_label: "TEM-77".into(),
            issue_url: "https://linear.app/acme/issue/TEM-77".into(),
            confirmed: true,
            moved: false,
            available_status: "Todo".into(),
            in_progress_status: "In Progress".into(),
            previous_state_id: None,
            claim_attachment_id: None,
            ticket_settled: true,
            clones: Vec::new(),
            worktree: Some(PendingWorktree {
                path: format!("ssh://box{wt_folder}"),
                branch: "me/tem-1-recovered".into(),
                branch_at: Some(before_oid),
                host_repo: Some(clone.display().to_string()),
                machine_target: Some(box_machine.target.clone()),
                machine_id: Some(box_machine.id.clone()),
                made_from: MadeFrom {
                    remote: Some(host_worktrees::remote_fingerprint(&origin_url)),
                    commit: None,
                    new_clone: None,
                },
            }),
        };
        super::record_pending_claim(&paths, &claim).unwrap();
        assert_eq!(poll(&view, &repo, 1, cx), None);
        assert!(!Path::new(&wt_folder).exists(), "interrupted worktree should be removed");
        assert!(!super::pending_claims_path(&paths).exists());
        let kept_oid = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "refs/heads/me/tem-1-recovered"])
                .current_dir(&clone)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        assert_eq!(kept_oid, after_oid, "moved pending branch must be preserved");
        view.read_with(cx, |app, cx| {
            let notice = app.core.read(cx).notice.as_deref().unwrap_or_default();
            assert!(
                notice.contains("TEM-77")
                    && notice.contains("me/tem-1-recovered")
                    && notice.contains("box")
                    && notice.contains(tempest_core::vcs::BRANCH_MOVED_ERROR),
                "poll recovery notice must report kept branch: {notice:?}"
            );
        });
    }

    #[test]
    fn kept_branch_recovery_redacts_slugged_and_split_tracker_keys_and_sensitive_labels() {
        let fake = FakeLinear::start();
        let secret = "lin_api_orchidfalconraven";
        fake.accept_api_key(secret);
        let store = MemoryStore::with(Saved {
            credentials: Credentials::ApiKey { key: secret.into() },
            account: None,
        });
        let auth = Auth::new(Arc::new(store), fake.endpoints.clone());
        let trackers = tempest_linear::Providers {
            linear: LinearIssueProvider::new(LinearClient::new(auth)),
            ..Default::default()
        };

        // 1. A slugged piece of the tracker key in the branch name is redacted.
        let branch = "me/tem-1-lin-api-orchidfalcon";
        let raw = format!(
            "The branch {branch} on box could not be deleted: {}",
            tempest_core::vcs::BRANCH_MOVED_ERROR
        );
        let redacted = super::redact_kept_branch_notice(
            &trackers,
            IssueTracker::Linear,
            "ssh://box/srv/wt",
            Some(branch),
            &raw,
        );
        assert!(
            !redacted.contains("orchidfalcon") && redacted.contains("[REDACTED]"),
            "{redacted:?}"
        );

        // 2. A tracker key split across two diagnostic lines is redacted before
        //    flattening with ` · `.
        let split_msg = "The branch me/tem-1 on box could not be deleted: lin_api_orchid\nfalconraven\nmore info";
        let redacted_split = super::redact_kept_branch_notice(
            &trackers,
            IssueTracker::Linear,
            "ssh://box/srv/wt",
            Some("me/tem-1"),
            split_msg,
        );
        for leaked in ["orchidfalcon", "falconraven", "\n"] {
            assert!(!redacted_split.contains(leaked), "{redacted_split:?}");
        }
        assert!(redacted_split.contains(" · more info"), "{redacted_split:?}");

        // 3. Replacing a 12-char branch or folder prefix must not break a full
        //    tracker key in the diagnostic and leave its suffix visible.
        let prefix_branch_msg = format!(
            "Problem deleting branch orchidfalcon on box: it is checked out at /other/{secret}"
        );
        let redacted_prefix_branch = super::redact_kept_branch_notice(
            &trackers,
            IssueTracker::Linear,
            "ssh://box/srv/wt",
            Some("orchidfalcon"),
            &prefix_branch_msg,
        );
        for leaked in ["orchidfalcon", "raven"] {
            assert!(!redacted_prefix_branch.contains(leaked), "{redacted_prefix_branch:?}");
        }
        let prefix_folder_msg = format!(
            "Problem deleting branch me/tem-1 on box: it is checked out at /other/{secret}"
        );
        let redacted_prefix_folder = super::redact_kept_branch_notice(
            &trackers,
            IssueTracker::Linear,
            "ssh://box/srv/orchidfalcon",
            Some("me/tem-1"),
            &prefix_folder_msg,
        );
        for leaked in ["orchidfalcon", "raven"] {
            assert!(!redacted_prefix_folder.contains(leaked), "{redacted_prefix_folder:?}");
        }

        // 4. A stored claim label whose prefix holds the tracker key is redacted,
        //    while a normal identifier stays visible.
        let short_fake = FakeLinear::start();
        short_fake.accept_api_key("DEMO1234");
        let short_store = MemoryStore::with(Saved {
            credentials: Credentials::ApiKey { key: "DEMO1234".into() },
            account: None,
        });
        let short_auth = Auth::new(Arc::new(short_store), short_fake.endpoints.clone());
        let short_trackers = tempest_linear::Providers {
            linear: LinearIssueProvider::new(LinearClient::new(short_auth)),
            ..Default::default()
        };
        assert_eq!(
            super::shown_claim_label(&short_trackers, IssueTracker::Linear, "DEMO1234-7"),
            "[REDACTED]"
        );
        assert_eq!(
            super::shown_claim_label(&short_trackers, IssueTracker::Linear, "TEM-98"),
            "TEM-98"
        );

        // 5. A stored claim label holding a credential for another service
        //    (e.g. a GitHub token, URL sign-in, or KEY=VALUE pair) is redacted
        //    even when unrelated to the connected tracker's key.
        let gh_token = "ghp_0123456789abcdef0123456789abcdef0123";
        let shown_gh = super::shown_claim_label(&trackers, IssueTracker::Linear, gh_token);
        assert!(!shown_gh.contains(gh_token), "{shown_gh:?}");
        let shown_kv =
            super::shown_claim_label(&trackers, IssueTracker::Linear, "me/PASSWORD=s3cretvalue");
        assert!(!shown_kv.contains("s3cretvalue"), "{shown_kv:?}");
        let shown_url = super::shown_claim_label(
            &trackers,
            IssueTracker::Linear,
            "https://alice:s3cret@example.test/TEM-1",
        );
        assert!(!shown_url.contains("s3cret") && !shown_url.contains("alice"), "{shown_url:?}");
    }

    /// Blocking `linear-pending-claims.json` prevents claiming any ticket in
    /// the tracker, and an interrupted local worktree creation is cleaned up
    /// without running the archive script (unless a `PendingLinearLaunch` or
    /// another live worktree already owns the ticket).
    #[gpui_kit::test]
    fn a_claim_that_cannot_be_saved_is_not_made_and_local_interrupted_claims_clean_up(
        cx: &mut TestAppContext,
    ) {
        use crate::app_view::ticket_hosts::PendingWorktree;

        let (_scratch, view, cx) = app_on_repo_in_root(cx);
        let (fake, repo) = connect(&view, cx);
        let (manager, paths) = view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            (core.manager.clone().unwrap(), core.paths.clone())
        });
        add_issue(&fake, "TEM-1", "Blocked claim", &[]);
        add_issue(&fake, "TEM-2", "Second ticket", &[]);

        // 1. Block `linear-pending-claims.json`: neither ticket is claimed at all.
        let claims_file = super::pending_claims_path(&paths);
        std::fs::create_dir_all(claims_file.join("in the way")).unwrap();
        let (error, _) = poll_for_error(&view, &repo, 2, cx);
        let error = error.expect("error reported");
        assert!(error.contains("Tempest could not save the claim"), "{error}");
        assert!(!error.contains("TEM-2"), "stops after first failure: {error}");
        for id in ["TEM-1", "TEM-2"] {
            assert_eq!((state(&fake, id).as_str(), fake.attachment_claim_id(id)), ("Todo", None));
        }
        std::fs::remove_dir_all(&claims_file).unwrap();

        // 2. Interrupted local worktree creation (even with a failing archive
        //    script!): removes the unprepared local worktree, removes its link,
        //    and returns the ticket to Todo.
        let settings = tempest_core::config::RepoSettings {
            archive_script: "exit 1".to_owned(),
            ..Default::default()
        };
        manager.lock().save_repo_settings(&repo.path, &settings).unwrap();
        let detail = ticket("TEM-1", "me/tem-1");
        let made = manager
            .lock()
            .create_worktree_from_issue_with_options(
                &repo.id,
                Some("tem-1-interrupted"),
                Some("me/tem-1-interrupted"),
                &detail,
                tempest_core::worktree::CreateWorktreeOptions {
                    prepare: tempest_core::worktree::PreparePolicy::Defer,
                },
            )
            .unwrap();
        let wt_path = made.worktree.path.clone();
        assert!(Path::new(&wt_path).exists());
        let client =
            view.read_with(cx, |app, cx| app.core.read(cx).trackers.linear.client().clone());
        let tempest_linear::ClaimOutcome::Claimed {
            issue,
            moved,
            previous_state_id,
            claim_attachment_id,
            ..
        } = client
            .claim_issue_for_worktree(
                "TEM-1",
                "Todo",
                Some("In Progress"),
                "old-mac",
                "claim-local-1",
                std::time::Duration::ZERO,
            )
            .unwrap()
        else {
            panic!("expected claimed");
        };
        let claim = super::PendingLinearClaim {
            claim_id: "claim-local-1".into(),
            tracker: IssueTracker::Linear,
            repo_id: repo.id.clone(),
            repo_path: repo.path.clone(),
            issue_id: issue.summary.id,
            issue_label: issue.summary.identifier,
            issue_url: issue.summary.url,
            confirmed: true,
            moved,
            available_status: "Todo".into(),
            in_progress_status: "In Progress".into(),
            previous_state_id,
            claim_attachment_id,
            ticket_settled: false,
            clones: Vec::new(),
            worktree: Some(PendingWorktree {
                path: wt_path.clone(),
                branch: "me/tem-1-interrupted".into(),
                branch_at: None,
                host_repo: None,
                machine_target: None,
                machine_id: None,
                made_from: MadeFrom::default(),
            }),
        };
        super::record_pending_claim(&paths, &claim).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.config.auto_pickup_disabled = Some(true);
                core.linear_auto.settled_claims = None;
                core.poll_linear_auto(cx);
            });
        });
        eventually(cx, "interrupted local worktree cleaned and ticket returned", |_| {
            !claims_file.exists()
                && !Path::new(&wt_path).exists()
                && state(&fake, "TEM-1") == "Todo"
        });
        assert!(IssueLinkStore::load(&paths).get(&wt_path).is_none());

        // 3. If a `PendingLinearLaunch` ALREADY took over the worktree, the
        //    stale pending claim is dropped without touching the worktree or ticket!
        let made2 = manager
            .lock()
            .create_worktree_from_issue(
                &repo.id,
                Some("tem-2-owned"),
                Some("me/tem-2-owned"),
                &ticket("TEM-2", "me/tem-2"),
            )
            .unwrap();
        let wt2_path = made2.worktree.path.clone();
        let tempest_linear::ClaimOutcome::Claimed {
            issue,
            moved,
            previous_state_id,
            claim_attachment_id,
            ..
        } = client
            .claim_issue_for_worktree(
                "TEM-2",
                "Todo",
                Some("In Progress"),
                "old-mac",
                "claim-local-2",
                std::time::Duration::ZERO,
            )
            .unwrap()
        else {
            panic!("expected claimed");
        };
        super::update_pending_launches(&paths, |map| {
            map.insert(
                wt2_path.clone(),
                super::PendingLinearLaunch {
                    tracker: IssueTracker::Linear,
                    repo_id: repo.id.clone(),
                    repo_path: repo.path.clone(),
                    worktree_path: wt2_path.clone(),
                    issue_label: "TEM-2".into(),
                    issue_title: "Second ticket".into(),
                    agent_kind: AgentKind::Claude,
                    prompt: "Go".into(),
                    unprepared: false,
                    prepare_warning: None,
                    jj_bookmark: None,
                    comments: 0,
                    images_of: None,
                    images_warning: None,
                    made_from: MadeFrom::default(),
                    state: super::LaunchState::Unstarted,
                    answers_cleaned: true,
                    extra: Default::default(),
                },
            );
        })
        .unwrap();
        super::record_pending_claim(
            &paths,
            &super::PendingLinearClaim {
                claim_id: "claim-local-2".into(),
                tracker: IssueTracker::Linear,
                repo_id: repo.id.clone(),
                repo_path: repo.path.clone(),
                issue_id: issue.summary.id,
                issue_label: issue.summary.identifier,
                issue_url: issue.summary.url,
                confirmed: true,
                moved,
                available_status: "Todo".into(),
                in_progress_status: "In Progress".into(),
                previous_state_id,
                claim_attachment_id,
                ticket_settled: false,
                clones: Vec::new(),
                worktree: Some(PendingWorktree {
                    path: wt2_path.clone(),
                    branch: "me/tem-2-owned".into(),
                    branch_at: None,
                    host_repo: None,
                    machine_target: None,
                    machine_id: None,
                    made_from: MadeFrom::default(),
                }),
            },
        )
        .unwrap();
        // If `linear-pending-launches.json` is temporarily unreadable, recovery
        // fails closed and leaves both the worktree and ticket alone.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let launches_file = super::pending_launches_path(&paths);
            std::fs::set_permissions(&launches_file, std::fs::Permissions::from_mode(0o000))
                .unwrap();
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    core.linear_auto.settled_claims = None;
                    core.poll_linear_auto(cx);
                });
            });
            eventually(cx, "recovery finishes fail-closed sweep", |cx| {
                view.read_with(cx, |app, cx| !app.core.read(cx).linear_auto.settling_claims)
            });
            std::fs::set_permissions(&launches_file, std::fs::Permissions::from_mode(0o600))
                .unwrap();
            assert!(claims_file.exists(), "claim stays pending when launch file is unreadable");
            assert!(Path::new(&wt2_path).exists(), "worktree preserved on unreadable launch file");
            assert_eq!(state(&fake, "TEM-2"), "In Progress");
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.linear_auto.settled_claims = None;
                core.poll_linear_auto(cx);
            });
        });
        eventually(cx, "stale claim dropped while launch keeps ownership", |_| {
            !claims_file.exists()
        });
        assert!(Path::new(&wt2_path).exists(), "worktree owned by PendingLinearLaunch stays");
        assert_eq!(state(&fake, "TEM-2"), "In Progress", "ticket stays In Progress");

        // 4. A replacement worktree at the same path on a DIFFERENT branch (with
        //    uncommitted edits) must NEVER be forcibly removed by recovery.
        let replacement = manager
            .lock()
            .create_worktree(&repo.id, "tem-1-replaced", Some("hotfix"), false)
            .unwrap();
        let rep_path = replacement.worktree.path.clone();
        std::fs::write(Path::new(&rep_path).join("work.txt"), "unsaved\n").unwrap();
        let removed = manager
            .lock()
            .discard_unprepared_worktree(&repo.id, &rep_path, "me/tem-1-interrupted")
            .unwrap();
        assert!(!removed, "must not remove a worktree on a different branch");
        assert!(Path::new(&rep_path).join("work.txt").exists(), "user edits preserved");
    }

    #[gpui_kit::test]
    fn two_worktrees_with_the_same_ticket_id_count_as_two_places(cx: &mut TestAppContext) {
        let (_scratch, view, cx) = app_on_repo(cx);
        let (fake, repo) = connect(&view, cx);
        let paths = view.read_with(cx, |app, cx| app.core.read(cx).paths.clone());

        let linear_tem7 = ticket("TEM-7", "me/tem-7-linear");
        let mut ptrack_tem7 = ticket("TEM-7", "me/tem-7-ptrack");
        ptrack_tem7.source = tempest_core::issue::IssueSource::Ptrack;
        ptrack_tem7.url = "https://ptrack.example.test/issue/TEM-7".to_owned();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let manager = core.manager.clone().unwrap();
                let mut manager = manager.lock();
                let wt1 = manager
                    .create_worktree_from_issue(
                        &repo.id,
                        Some("tem-7-linear"),
                        Some("me/tem-7-linear"),
                        &linear_tem7,
                    )
                    .unwrap();
                let wt2 = manager
                    .create_worktree_from_issue(
                        &repo.id,
                        Some("tem-7-ptrack"),
                        Some("me/tem-7-ptrack"),
                        &ptrack_tem7,
                    )
                    .unwrap();
                core.issue_links.insert(wt1.worktree.path.clone(), linear_tem7.to_linked());
                core.issue_links.insert(wt2.worktree.path.clone(), ptrack_tem7.to_linked());
                core.worktrees.insert(repo.id.clone(), manager.worktrees(&repo.id));
            });
        });

        for id in ["TEM-7", "TEM-8", "TEM-9"] {
            add_issue(&fake, id, "Fix it", &[]);
        }

        // Both worktrees count as taken places, while the identifier set keeps
        // TEM-7 once for skipping copies.
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.taken_ticket_places(&repo), 2);
            assert_eq!(core.active_ticket_identifiers(&repo.id), ["TEM-7".to_owned()].into());
        });

        // 1. At capacity (2/2), pickup stops at its first check without asking
        //    the tracker, both on startup recovery and on later polls.
        for recovered in [false, true] {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    if recovered {
                        core.linear_auto.recovered_on_startup.insert(repo.path.clone());
                    } else {
                        core.linear_auto.recovered_on_startup.remove(&repo.path);
                    }
                    // Even with the global agent cap full, a repo at its own
                    // limit is not waiting on the global cap.
                    core.config.max_concurrent_agents = Some(1);
                    core.hosted.insert("t1".into(), hosted_agent(Some("working")));
                });
            });
            assert_eq!(poll(&view, &repo, 2, cx), None, "recovered: {recovered}");
            assert!(
                fake.requests().is_empty(),
                "tracker should not be queried at 2/2 (recovered: {recovered})"
            );
            view.read_with(cx, |app, cx| {
                let core = app.core.read(cx);
                let status = &core.linear_auto.status[&repo.path];
                assert_eq!(status.active_count, 2);
                assert_eq!(status.waiting, None);
            });
        }

        // 2. With room for 3, there is only 1 free place: TEM-7 is still
        //    skipped, TEM-8 is taken, and TEM-9 stays Todo.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.config.max_concurrent_agents = None;
                core.hosted.clear();
            });
        });
        assert_eq!(poll(&view, &repo, 3, cx), None);
        assert_eq!(state(&fake, "TEM-7"), "Todo");
        assert_eq!(state(&fake, "TEM-8"), "In Progress");
        assert_eq!(state(&fake, "TEM-9"), "Todo");
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.taken_ticket_places(&repo), 3);
            assert_eq!(core.linear_auto.status[&repo.path].active_count, 3);
        });

        // 3. A host worktree that is both listed and on record counts once,
        //    while a distinct unlisted host worktree with the same ticket ID
        //    counts as its own place.
        let listed_host = "ssh://box/home/me/wt-host-listed";
        let unlisted_host = "ssh://box/home/me/wt-host-unlisted";
        leave_launches(
            &paths,
            &[(listed_host, "TEM-7", &repo, true), (unlisted_host, "TEM-7", &repo, true)],
            &MadeFrom::default(),
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.host_folders.repos.push(HostRepo {
                    machine: "box".into(),
                    name: "app".into(),
                    path: "/home/me/app".into(),
                    local_repo: Some(repo.path.clone()),
                    origin: None,
                    managed: false,
                });
                core.host_folders.folders.push(tempest_core::hosts::HostFolder {
                    machine: "box".into(),
                    path: "/home/me/wt-host-listed".into(),
                    name: "wt-host-listed".into(),
                    title: None,
                    repo: Some("/home/me/app".into()),
                    branch: Some("me/tem-7".into()),
                });
                core.issue_links.show(IssueLinksOnDisk::read(&paths));
                core.show_launches_on_record(super::LaunchesOnRecord::read(&paths), cx);
                // 3 local (TEM-7, TEM-7, TEM-8) + 1 listed host (counted once
                // despite also being on record) + 1 unlisted host on record = 5.
                assert_eq!(core.taken_ticket_places(&repo), 5);
            });
        });

        // 4. Two local worktrees linked to the very same Linear ticket also
        //    count as two places.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                for path in
                    core.worktrees[&repo.id].iter().map(|wt| wt.path.clone()).collect::<Vec<_>>()
                {
                    if core.issue_links.contains_key(&path) {
                        core.issue_links.insert(path, linear_tem7.to_linked());
                    }
                }
                assert_eq!(core.active_ticket_identifiers(&repo.id), ["TEM-7".to_owned()].into());
                assert_eq!(core.taken_ticket_places(&repo), 5);
            });
        });

        // 5. A single-slash host path and a network-share double-slash host
        //    path are distinct in pickup's live capacity check too.
        let single_slash = "ssh://box/server/share/task";
        let double_slash = "ssh://box//server/share/task";
        leave_launches(
            &paths,
            &[(single_slash, "TEM-10", &repo, true), (double_slash, "TEM-11", &repo, true)],
            &MadeFrom::default(),
        );
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.host_folders.folders.clear();
                core.issue_links.show(IssueLinksOnDisk::read(&paths));
                core.show_launches_on_record(super::LaunchesOnRecord::read(&paths), cx);
                assert_eq!(core.taken_ticket_places(&repo), 5);
            });
        });
        assert_eq!(poll(&view, &repo, 5, cx), None);
        assert_eq!(state(&fake, "TEM-9"), "Todo");

        // And when only the single-slash host path is linked, the unlinked
        // double-slash host path does not borrow its link or take a place.
        let _ = std::fs::remove_file(super::pending_launches_path(&paths));
        IssueLinkStore::update(&paths, |links| {
            links.remove(double_slash);
        })
        .unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.host_folders.folders.push(tempest_core::hosts::HostFolder {
                    machine: "box".into(),
                    path: "/server/share/task".into(),
                    name: "task-single".into(),
                    title: None,
                    repo: Some("/home/me/app".into()),
                    branch: Some("me/tem-10".into()),
                });
                core.host_folders.folders.push(tempest_core::hosts::HostFolder {
                    machine: "box".into(),
                    path: "//server/share/task".into(),
                    name: "task-double".into(),
                    title: None,
                    repo: Some("/home/me/app".into()),
                    branch: Some("me/other".into()),
                });
                core.issue_links.show(IssueLinksOnDisk::read(&paths));
                core.show_launches_on_record(super::LaunchesOnRecord::read(&paths), cx);
                assert_eq!(core.taken_ticket_places(&repo), 4);
            });
        });
        assert_eq!(poll(&view, &repo, 5, cx), None);
        assert_eq!(state(&fake, "TEM-9"), "In Progress");
        view.read_with(cx, |app, cx| {
            let core = app.core.read(cx);
            assert_eq!(core.taken_ticket_places(&repo), 5);
            assert_eq!(core.linear_auto.status[&repo.path].active_count, 5);
        });
    }

    /// Keeps a sign-in it cannot read, as a Keychain that is locked does.
    struct UnreadableStore(IssueTracker);

    impl tempest_linear::credentials::CredentialStore for UnreadableStore {
        fn load(&self) -> tempest_linear::Result<Option<Saved>> {
            Err(tempest_linear::Error::Store(self.0, "it is locked".into()))
        }

        fn save(&self, _: &Saved) -> tempest_linear::Result<()> {
            unreachable!("nothing is saved")
        }

        fn clear(&self) -> tempest_linear::Result<()> {
            unreachable!("nothing is cleared")
        }

        fn lock(&self) -> tempest_linear::Result<Box<dyn Send>> {
            Ok(Box::new(()))
        }
    }

    #[test]
    fn saved_launch_text_has_the_trackers_key_taken_out() {
        const LINEAR_KEY: &str = "lin_api_SecretKey12345";
        const PTRACK_KEY: &str = "ptrack_SecretKey98765";
        let linear_fake = FakeLinear::start();
        linear_fake.accept_api_key(LINEAR_KEY);
        let ptrack_fake = FakeLinear::start_ptrack();
        ptrack_fake.accept_api_key(PTRACK_KEY);

        let providers =
            |linear_store: Arc<dyn tempest_linear::credentials::CredentialStore>,
             ptrack_store: Arc<dyn tempest_linear::credentials::CredentialStore>| {
                tempest_core::config::PerTracker {
                    linear: LinearIssueProvider::new(LinearClient::new(Auth::new(
                        linear_store,
                        linear_fake.endpoints.clone(),
                    ))),
                    ptrack: LinearIssueProvider::new(LinearClient::new(Auth::ptrack(ptrack_store))),
                }
            };
        let connected = providers(
            Arc::new(MemoryStore::with(Saved {
                credentials: Credentials::ApiKey { key: LINEAR_KEY.into() },
                account: None,
            })),
            Arc::new(MemoryStore::with(Saved {
                credentials: Credentials::Ptrack {
                    address: ptrack_fake.address(),
                    key: PTRACK_KEY.into(),
                    can_write: true,
                },
                account: None,
            })),
        );
        let signed_out =
            providers(Arc::new(MemoryStore::default()), Arc::new(MemoryStore::default()));
        let locked = providers(
            Arc::new(UnreadableStore(IssueTracker::Linear)),
            Arc::new(UnreadableStore(IssueTracker::Ptrack)),
        );

        let make = |tracker, label: &str, title: &str| super::PendingLinearLaunch {
            tracker,
            repo_id: "r".into(),
            repo_path: "/r".into(),
            worktree_path: "ssh://box/home/me/wt".into(),
            issue_label: label.into(),
            issue_title: title.into(),
            agent_kind: AgentKind::Claude,
            prompt: "Do it".into(),
            unprepared: false,
            prepare_warning: None,
            jj_bookmark: None,
            comments: 0,
            images_of: None,
            images_warning: None,
            made_from: MadeFrom::default(),
            state: super::LaunchState::Unstarted,
            answers_cleaned: true,
            extra: Default::default(),
        };

        // Exact case, lowercase, ANSI-split and multiline keys are removed
        // before uppercasing in `failed`.
        for label in [
            format!("tem-9 {LINEAR_KEY}"),
            format!("tem-9 {}", LINEAR_KEY.to_lowercase()),
            "tem-9 lin_api_\x1b[31mSecretKey12345".into(),
            "tem-9 lin_api_\nSecretKey12345".into(),
        ] {
            let launch = make(IssueTracker::Linear, &label, &format!("Fix {LINEAR_KEY}"));
            let failed = launch.failed(&connected, "box is out of reach".into());
            assert_eq!(failed.id, label.to_ascii_uppercase(), "{label:?}");
            assert_eq!(failed.shown_id, "TEM-9 [REDACTED]", "{label:?}");
            assert_eq!(failed.error(), "TEM-9 [REDACTED]: box is out of reach", "{label:?}");
            assert_eq!(launch.shown_title(&connected), "Fix [REDACTED]");
        }

        // F5: Retry bookkeeping still matches the original unredacted uppercase
        // ID while `error()` shows only the redacted `shown_id`.
        let raw_label = format!("tem-9 {LINEAR_KEY}");
        let mut bookkeeping = make(IssueTracker::Linear, &raw_label, "Task");
        bookkeeping.answers_cleaned = false;
        let failed = bookkeeping.failed(&connected, "box is out of reach".into());
        assert_eq!(failed.error(), "[REDACTED]: box is out of reach");
        let skipped = super::SkippedTicket {
            ticket: failed,
            due_at: super::CooldownClock::now().after(super::FAILURE_COOLDOWN),
            seen_available: false,
        };
        assert!(skipped.is_begun_in(&[("/other/wt".into(), raw_label.to_ascii_uppercase())]));

        // A ptrack launch uses ptrack's key, not Linear's.
        let ptrack_launch =
            make(IssueTracker::Ptrack, &format!("pt-7 {PTRACK_KEY}"), &format!("Use {PTRACK_KEY}"));
        assert_eq!(ptrack_launch.failed(&connected, "no".into()).error(), "PT-7 [REDACTED]: no");
        assert_eq!(ptrack_launch.shown_title(&connected), "Use [REDACTED]");

        // Signed out or with a locked Keychain: anything other than a bare
        // identifier is hidden, while a bare identifier stays readable.
        for trackers in [&signed_out, &locked] {
            let poisoned =
                make(IssueTracker::Linear, &format!("TEM-9 {LINEAR_KEY}"), "Plain title");
            assert_eq!(poisoned.failed(trackers, "no".into()).error(), "[REDACTED]: no");
            assert_eq!(poisoned.shown_label(trackers), "[REDACTED]");
            assert_eq!(poisoned.shown_title(trackers), "[REDACTED]");

            let clean = make(IssueTracker::Linear, "tem-9", "Plain title");
            assert_eq!(clean.failed(trackers, "no".into()).error(), "TEM-9: no");
            assert_eq!(clean.shown_label(trackers), "tem-9");
        }

        // F2: A legacy launch (without `answersCleaned`) hides any non-bare ID
        // and title even after rotating to another API key or switching Linear
        // to its Claude connector.
        let rotated = providers(
            Arc::new(MemoryStore::with(Saved {
                credentials: Credentials::ApiKey { key: "lin_api_OtherKey99999".into() },
                account: None,
            })),
            Arc::new(MemoryStore::with(Saved {
                credentials: Credentials::Ptrack {
                    address: ptrack_fake.address(),
                    key: "ptrack_OtherKey99999".into(),
                    can_write: true,
                },
                account: None,
            })),
        );
        let claude = providers(
            Arc::new(MemoryStore::with(Saved {
                credentials: Credentials::Claude { mcp_server: None },
                account: None,
            })),
            Arc::new(MemoryStore::default()),
        );
        for trackers in [&rotated, &claude] {
            let mut legacy = make(
                IssueTracker::Linear,
                &format!("TEM-9 {LINEAR_KEY}"),
                &format!("Fix {LINEAR_KEY}"),
            );
            legacy.answers_cleaned = false;
            assert_eq!(legacy.failed(trackers, "no".into()).error(), "[REDACTED]: no");
            assert_eq!(legacy.shown_label(trackers), "[REDACTED]");
            assert_eq!(legacy.shown_title(trackers), "[REDACTED]");

            let mut bare_legacy = make(IssueTracker::Linear, "TEM-9", &format!("Fix {LINEAR_KEY}"));
            bare_legacy.answers_cleaned = false;
            assert_eq!(bare_legacy.failed(trackers, "no".into()).error(), "TEM-9: no");
            assert_eq!(bare_legacy.shown_title(trackers), "[REDACTED]");

            // F11: An 8+ character alphanumeric team prefix (such as a former
            // key like `DEMO1234-7`) is not treated as a safe legacy ID.
            let mut key_prefix_legacy = make(IssueTracker::Ptrack, "DEMO1234-7", "Task");
            key_prefix_legacy.answers_cleaned = false;
            assert_eq!(key_prefix_legacy.failed(trackers, "no".into()).error(), "[REDACTED]: no");
            assert_eq!(key_prefix_legacy.shown_label(trackers), "[REDACTED]");
        }

        // F3/F5/F2/F7: A host error that repeats the tracker key through a
        // worktree folder name hides the folder path and name too — connected,
        // signed out, and on a legacy launch after rotating to another key.
        let mut slug_wt = make(IssueTracker::Ptrack, "PT-9", "Task");
        slug_wt.worktree_path = "ssh://box/home/me/pt-9-ptrack-secretkey98765".into();
        let why =
            "/home/me/pt-9-ptrack-secretkey98765 on box is no longer a worktree of this repository";
        let failed = slug_wt.failed(&connected, why.into()).error();
        assert!(!failed.contains("secretkey98765"), "{failed}");
        assert_eq!(failed, "PT-9: [REDACTED] on box is no longer a worktree of this repository");
        let failed_signed_out = slug_wt.failed(&signed_out, why.into()).error();
        assert!(!failed_signed_out.contains("secretkey98765"), "{failed_signed_out}");
        assert_eq!(
            failed_signed_out,
            "PT-9: [REDACTED] on box is no longer a worktree of this repository"
        );
        let mut legacy_slug = slug_wt.clone();
        legacy_slug.answers_cleaned = false;
        let failed_rotated = legacy_slug.failed(&rotated, why.into()).error();
        assert!(!failed_rotated.contains("secretkey98765"), "{failed_rotated}");
        assert_eq!(
            failed_rotated,
            "PT-9: [REDACTED] on box is no longer a worktree of this repository"
        );

        // F3/F9: Prompt redaction bridges both spaces (from `one_line`) and
        // `> ` Markdown blockquote markers (from `quote_lines`).
        let mut formatted_prompt = make(IssueTracker::Linear, "TEM-9", "Task");
        formatted_prompt.prompt =
            "Title: Fix lin_api_ SecretKey12345\n> lin_api_\n> SecretKey12345\n> ok".into();
        assert_eq!(
            formatted_prompt.shown_prompt(&connected, false),
            "Title: Fix [REDACTED]\n> [REDACTED]\n> ok"
        );

        // F14: `prepare` redacts `prepareWarning` before writing it to disk so
        // rotating keys before recovery cannot expose the earlier key.
        let dir = tempfile::tempdir().unwrap();
        let paths = super::Paths::new(dir.path());
        let mut prepared = make(IssueTracker::Ptrack, "PT-9", "Task");
        prepared.worktree_path = "ssh://box/home/me/pt-9-ptrack-secretkey98765".into();
        prepared.unprepared = true;
        prepared.record_new(&paths).unwrap();
        let err = prepared
            .prepare(&paths, &connected, || {
                Err(format!("setup rejected {PTRACK_KEY} in /home/me/pt-9-ptrack-secretkey98765"))
            })
            .unwrap_err();
        assert!(!err.contains(PTRACK_KEY), "{err}");
        assert!(!err.contains("secretkey98765"), "{err}");
        assert_eq!(
            err,
            "The prepare script could not be run: setup rejected [REDACTED] in [REDACTED]"
        );
        let raw_on_disk = std::fs::read_to_string(super::pending_launches_path(&paths)).unwrap();
        assert!(!raw_on_disk.contains(PTRACK_KEY), "{raw_on_disk}");
        let loaded = super::load_pending_launches(&paths).remove(&prepared.worktree_path).unwrap();
        assert_eq!(
            loaded.shown_prepare_warning(&rotated, true).as_deref(),
            Some("The prepare script could not be run: setup rejected [REDACTED] in [REDACTED]")
        );
        assert_eq!(
            prepared.prepare(&paths, &connected, || {
                Ok(Some(format!(
                    "Prepare failed: setup rejected {PTRACK_KEY} in /home/me/pt-9-ptrack-secretkey98765"
                )))
            }),
            Ok(())
        );
        let loaded = super::load_pending_launches(&paths).remove(&prepared.worktree_path).unwrap();
        assert_eq!(
            loaded.shown_prepare_warning(&rotated, true).as_deref(),
            Some("Prepare failed: setup rejected [REDACTED] in [REDACTED]")
        );

        // F15/F18: A `list_again` warning naming a key-derived host worktree
        // path (including one whose `shown_path` had URL credentials stripped)
        // is redacted via `shown_error`.
        let relist_warning = format!(
            "The branch of {} is not shown for now, as box could not list its worktrees: \
             rejected {PTRACK_KEY}",
            slug_wt.worktree_path
        );
        assert_eq!(
            slug_wt.shown_error(&connected, &relist_warning),
            "The branch of [REDACTED] is not shown for now, as box could not list its worktrees: \
             rejected [REDACTED]"
        );

        // F19/F21: `save_images` and `shown_prompt` hide a key-derived worktree
        // folder in both rebuilt attachment paths and unsaved-image warnings
        // before writing to disk.
        let img_worktree = dir.path().join("pt-9-ptrack-secretkey98765");
        std::fs::create_dir_all(&img_worktree).unwrap();
        let img_path = img_worktree.to_string_lossy().into_owned();
        let mut img_launch = make(IssueTracker::Ptrack, "PT-9", "Task");
        img_launch.worktree_path = img_path.clone();
        let img_issue = ticket("PT-9", "me/task");
        let img_settings = super::PromptSettings::default();
        let make_images = || {
            super::DownloadedImages::fetch(
                std::time::Instant::now(),
                [(
                    "/files/1".to_owned(),
                    tempest_core::issue::images::IssueImage {
                        name: "shot".into(),
                        url: "/files/1".into(),
                    },
                )],
                |_| Ok(PNG.to_vec()),
            )
        };
        img_launch.prompt_without_images(&img_issue, &make_images(), &img_settings);
        img_launch.record_new(&paths).unwrap();
        img_launch.save_images(
            &paths,
            &connected,
            &img_issue,
            make_images(),
            &img_settings,
            |images| Err(images.unsaved(&format!("could not create {img_path}/.tempest"))),
        );
        let warn = img_launch.images_warning.as_deref().unwrap_or_default();
        assert!(!warn.contains("secretkey98765"), "{warn}");
        assert!(warn.contains("could not create [REDACTED]/.tempest"), "{warn}");
        assert!(!img_launch.prompt.contains("secretkey98765"), "{}", img_launch.prompt);
        assert!(
            img_launch.prompt.contains("could not create [REDACTED]/.tempest"),
            "{}",
            img_launch.prompt
        );

        img_launch.save_images(
            &paths,
            &connected,
            &img_issue,
            make_images(),
            &img_settings,
            |images| Ok(images.save(&img_worktree, None)),
        );
        assert!(!img_launch.prompt.contains("secretkey98765"), "{}", img_launch.prompt);
        assert!(
            img_launch.prompt.contains("- @[REDACTED]/.tempest/issue-images/image-1.png (shot"),
            "{}",
            img_launch.prompt
        );
        let stored = super::load_pending_launches(&paths).remove(&img_path).unwrap();
        assert!(!stored.prompt.contains("secretkey98765"), "{}", stored.prompt);
    }

    #[gpui_kit::test]
    fn a_saved_launch_does_not_show_the_trackers_key_when_resumed_or_failing(
        cx: &mut TestAppContext,
    ) {
        const LINEAR_KEY: &str = "lin_api_SecretKey12345";
        const PTRACK_KEY: &str = "ptrack_SecretKey98765";
        let (scratch, view, cx) = app_on_repo_in_root(cx);
        let linear_fake = FakeLinear::start();
        linear_fake.accept_api_key(LINEAR_KEY);
        let ptrack_fake = FakeLinear::start_ptrack();
        ptrack_fake.accept_api_key(PTRACK_KEY);
        let (repo, paths) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let linear_auth = Auth::new(
                    Arc::new(MemoryStore::with(Saved {
                        credentials: Credentials::ApiKey { key: LINEAR_KEY.into() },
                        account: None,
                    })),
                    linear_fake.endpoints.clone(),
                );
                let ptrack_auth = Auth::ptrack(Arc::new(MemoryStore::with(Saved {
                    credentials: Credentials::Ptrack {
                        address: ptrack_fake.address(),
                        key: PTRACK_KEY.into(),
                        can_write: true,
                    },
                    account: None,
                })));
                core.trackers.linear = LinearIssueProvider::new(LinearClient::new(linear_auth));
                core.trackers.ptrack = LinearIssueProvider::new(LinearClient::new(ptrack_auth));
                (core.repos[0].clone(), core.paths.clone())
            })
        });
        let file = super::pending_launches_path(&paths);
        let pending = |tracker: &str, path: &str, label: &str, title: &str, cleaned: bool| {
            let mut entry = json!({
                "tracker": tracker, "repoId": repo.id, "repoPath": repo.path,
                "worktreePath": path, "issueLabel": label, "issueTitle": title,
                "agentKind": "claude", "prompt": "Go on with it",
            });
            if cleaned {
                entry["answersCleaned"] = json!(true);
            }
            entry
        };

        // 1. Saved host launches that cannot be resumed (including a fourth so
        //    the notice has "Also failed:", and a ptrack launch on a repo now
        //    on Linear) never expose the key in the notice or in Settings /
        //    the title bar tooltip (`error_text`).
        let left = json!({
            "ssh://box/home/me/wt-1": pending(
                "linear",
                "ssh://box/home/me/wt-1",
                &format!("TEM-1 {LINEAR_KEY}"),
                "Task",
                true,
            ),
            "ssh://box/home/me/wt-2": pending(
                "linear",
                "ssh://box/home/me/wt-2",
                &format!("TEM-2 {}", LINEAR_KEY.to_lowercase()),
                "Task",
                true,
            ),
            "ssh://box/home/me/wt-3": pending(
                "ptrack",
                "ssh://box/home/me/wt-3",
                &format!("PT-3 {PTRACK_KEY}"),
                "Task",
                true,
            ),
            "ssh://box/home/me/wt-4": pending(
                "linear",
                "ssh://box/home/me/wt-4",
                &format!("TEM-4 {LINEAR_KEY}"),
                "Task",
                true,
            ),
        });
        std::fs::write(&file, left.to_string()).unwrap();
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("unreachable host launches fail");
        let notice = view.read_with(cx, |app, cx| app.core_notice(cx)).unwrap_or_default();
        for text in [&error, &notice] {
            assert!(!text.contains(LINEAR_KEY), "{text}");
            assert!(!text.contains(&LINEAR_KEY.to_lowercase()), "{text}");
            assert!(!text.contains(PTRACK_KEY), "{text}");
            assert!(text.contains("TEM-1 [REDACTED]: "), "{text}");
            assert!(text.contains("TEM-2 [REDACTED]: "), "{text}");
            assert!(text.contains("PT-3 [REDACTED]: "), "{text}");
        }
        assert!(error.contains("TEM-4 [REDACTED]: "), "{error}");
        assert!(notice.contains("Also failed: TEM-4 [REDACTED]."), "{notice}");

        // 2. Resuming a saved launch hides the key in its ticket ID, title,
        //    saved prompt (F4/F6), saved prepare warning (F8), and saved image
        //    warning — including when `one_line` had folded a newline inside
        //    the key into a plain space (F1).
        let mut resumed = pending(
            "linear",
            &scratch.worktree,
            &format!("TEM-5 {LINEAR_KEY}"),
            &format!("Fix {LINEAR_KEY}"),
            true,
        );
        resumed["prompt"] = json!(format!("Work on TEM-5 {LINEAR_KEY}: Fix {LINEAR_KEY}"));
        resumed["unprepared"] = json!(false);
        resumed["prepareWarning"] = json!(format!("Prepare failed in /work/tem-5-{LINEAR_KEY}"));
        resumed["imagesWarning"] = json!("Image of TEM-5 lin_api_ SecretKey12345 missing");
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.first_prompts.clear());
        });
        std::fs::write(&file, json!({ &scratch.worktree: resumed }).to_string()).unwrap();
        assert_eq!(poll_for_error(&view, &repo, 1, cx).0, None);
        let notice = view.read_with(cx, |app, cx| app.core_notice(cx)).unwrap_or_default();
        assert!(!notice.contains(LINEAR_KEY), "{notice}");
        assert!(!notice.contains("SecretKey12345"), "{notice}");
        assert!(
            notice.contains("Resumed agent for Linear issue TEM-5 [REDACTED] (Fix [REDACTED]) in "),
            "{notice}"
        );
        assert!(notice.contains("Prepare failed in /work/tem-5-[REDACTED]"), "{notice}");
        assert!(notice.contains("Image of TEM-5 [REDACTED] missing"), "{notice}");
        view.read_with(cx, |app, cx| {
            let prompts: Vec<&String> = app.core.read(cx).first_prompts.values().collect();
            assert!(!prompts.is_empty());
            for prompt in prompts {
                assert!(!prompt.contains(LINEAR_KEY), "{prompt}");
                assert_eq!(prompt, "Work on TEM-5 [REDACTED]: Fix [REDACTED]");
            }
        });

        // 3. Re-fetching images for a saved launch hides the key in both its
        //    `issueLabel` and its saved `imagesOf` reference when the fetch fails.
        let mut with_images = pending(
            "linear",
            &scratch.worktree,
            &format!("TEM-6 {LINEAR_KEY}"),
            "Images task",
            true,
        );
        with_images["imagesOf"] = json!({
            "source": "linear",
            "number": 6,
            "title": "Images task",
            "url": format!("https://linear.app/{LINEAR_KEY}/issue/TEM-6/images-task"),
            "identifier": format!("TEM-6 {LINEAR_KEY}"),
        });
        std::fs::write(&file, json!({ &scratch.worktree: with_images }).to_string()).unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.linear_auto.recovered_on_startup.remove(&repo.path);
            });
        });
        assert_eq!(poll_for_error(&view, &repo, 1, cx).0, None);
        let notice = view.read_with(cx, |app, cx| app.core_notice(cx)).unwrap_or_default();
        assert!(!notice.contains(LINEAR_KEY), "{notice}");
        assert!(!notice.contains(&LINEAR_KEY.to_lowercase()), "{notice}");
        assert!(
            notice.contains(
                "The agent did not get the images of Linear issue TEM-6 [REDACTED]: \
                 No Linear issue TEM-6 [REDACTED] found."
            ),
            "{notice}"
        );

        // 4. Legacy launches (without `answersCleaned`) are given up cleanly
        //    instead of starting an agent with `"[REDACTED]"` (F10), never
        //    refetch `imagesOf` (F11), and never expose an old key in notices
        //    or Settings even after rotating keys or switching to Claude (F1/F2).
        //    Keep `slots == 0` via `auto_pickup_disabled` so Claude mode tests
        //    recovery without invoking an external `claude` binary.
        for credentials in [
            Credentials::ApiKey { key: "lin_api_RotatedKey999".into() },
            Credentials::Claude { mcp_server: None },
        ] {
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, _| {
                    core.config.auto_pickup_disabled = Some(true);
                    core.trackers.linear = LinearIssueProvider::new(LinearClient::new(Auth::new(
                        Arc::new(MemoryStore::with(Saved { credentials, account: None })),
                        linear_fake.endpoints.clone(),
                    )));
                    core.linear_auto.recovered_on_startup.remove(&repo.path);
                    core.linear_auto.status.remove(&repo.path);
                    core.first_prompts.clear();
                });
            });
            let mut legacy = pending(
                "linear",
                &scratch.worktree,
                &format!("TEM-6 {LINEAR_KEY}"),
                &format!("Fix {LINEAR_KEY}"),
                false,
            );
            legacy["prompt"] = json!(format!("Legacy prompt with {LINEAR_KEY}"));
            legacy["unprepared"] = json!(false);
            legacy["prepareWarning"] = json!(format!("Prepare failed in /work/{LINEAR_KEY}"));
            legacy["imagesWarning"] = json!("Image of TEM-6 lin_api_ SecretKey12345 missing");
            std::fs::write(&file, json!({ &scratch.worktree: legacy }).to_string()).unwrap();
            view.update(cx, |app, cx| {
                app.core.update(cx, |core, cx| {
                    core.linear_auto.last_poll.clear();
                    core.poll_linear_auto(cx);
                });
            });
            wait_for_poll(&view, &repo, cx);
            let notice = view.read_with(cx, |app, cx| app.core_notice(cx)).unwrap_or_default();
            let error = view
                .read_with(cx, |app, cx| {
                    app.core.read(cx).linear_auto.status[&repo.path].error_text()
                })
                .unwrap_or_default();
            for text in [&notice, &error] {
                assert!(!text.contains(LINEAR_KEY), "{text}");
                assert!(!text.contains("SecretKey12345"), "{text}");
                assert!(
                    text.contains(
                        "[REDACTED]: Its agent was not started: its saved launch came from an \
                         older version of Tempest and was not resumed automatically."
                    ),
                    "{text}"
                );
            }
            assert!(!file.exists(), "legacy launch is dropped once given up");
            view.read_with(cx, |app, cx| {
                assert!(
                    app.core.read(cx).first_prompts.is_empty(),
                    "legacy launch must not start an agent with [REDACTED]"
                );
            });
        }
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| core.config.auto_pickup_disabled = None);
        });

        // 5. Signed out, a saved launch whose ID is not a bare identifier
        //    shows `[REDACTED]`, while a bare identifier stays readable.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.trackers.linear = LinearIssueProvider::new(LinearClient::new(Auth::new(
                    Arc::new(MemoryStore::default()),
                    linear_fake.endpoints.clone(),
                )));
                core.linear_auto.recovered_on_startup.remove(&repo.path);
            });
        });
        let left = json!({
            "ssh://box/home/me/wt-poisoned": pending(
                "linear",
                "ssh://box/home/me/wt-poisoned",
                &format!("TEM-7 {LINEAR_KEY}"),
                "Task",
                false,
            ),
            "ssh://box/home/me/wt-clean": pending(
                "linear",
                "ssh://box/home/me/wt-clean",
                "TEM-8",
                "Task",
                false,
            ),
        });
        std::fs::write(&file, left.to_string()).unwrap();
        let (error, _) = poll_for_error(&view, &repo, 1, cx);
        let error = error.expect("host launches fail");
        let notice = view.read_with(cx, |app, cx| app.core_notice(cx)).unwrap_or_default();
        for text in [&error, &notice] {
            assert!(!text.contains(LINEAR_KEY), "{text}");
            assert!(text.contains("[REDACTED]: "), "{text}");
            assert!(text.contains("TEM-8: "), "{text}");
        }
    }

    #[gpui_kit::test]
    fn a_started_launch_that_cannot_be_listed_does_not_show_the_trackers_key(
        cx: &mut TestAppContext,
    ) {
        const KEY: &str = "lin_api_SecretKey12345";
        let (scratch, view, cx) = app_on_repo(cx);
        let Some((_host, home)) = linux_host("tl", &scratch, &view, cx) else {
            return;
        };
        let fake = FakeLinear::start();
        fake.accept_api_key(KEY);
        let (repo, paths) = view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                let auth = Auth::new(
                    Arc::new(MemoryStore::with(Saved {
                        credentials: Credentials::ApiKey { key: KEY.into() },
                        account: None,
                    })),
                    fake.endpoints.clone(),
                );
                core.trackers.linear = LinearIssueProvider::new(LinearClient::new(auth));
                (core.repos[0].clone(), core.paths.clone())
            })
        });
        let folder = format!("{home}/tem-9-lin-api-secretkey12345");
        std::fs::create_dir_all(&folder).unwrap();
        let host_path = format!("ssh://box{folder}");
        let mark = super::mark_unstarted(&paths).unwrap();
        std::fs::remove_file(super::unstarted_mark(&paths, &mark)).unwrap();
        let launch = json!({
            "tracker": "linear", "repoId": repo.id, "repoPath": repo.path,
            "worktreePath": host_path, "issueLabel": format!("TEM-9 {KEY}"),
            "issueTitle": "Task", "agentKind": "claude", "prompt": "Go on",
            "unstarted": mark.to_string(), "answersCleaned": true,
        });
        std::fs::write(
            super::pending_launches_path(&paths),
            json!({ &host_path: launch }).to_string(),
        )
        .unwrap();

        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.linear_auto.listed_started = None;
                core.list_started_launches(cx);
            });
        });
        eventually(cx, "started launch listing finishes", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).linear_auto.listing_started)
        });
        let notice = view.read_with(cx, |app, cx| app.core_notice(cx)).unwrap_or_default();
        assert!(!notice.contains(KEY), "{notice}");
        assert!(!notice.contains("secretkey12345"), "{notice}");
        assert_eq!(
            notice,
            "Could not list the worktree of TEM-9 [REDACTED]: [REDACTED] on box is no longer \
             a worktree of this repository."
        );

        // Signed out, a poisoned ID and worktree folder both become `[REDACTED]`.
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, _| {
                core.trackers.linear = LinearIssueProvider::new(LinearClient::new(Auth::new(
                    Arc::new(MemoryStore::default()),
                    fake.endpoints.clone(),
                )));
                core.linear_auto.unlisted.clear();
                core.notice.clear();
            });
        });
        std::fs::write(
            super::pending_launches_path(&paths),
            json!({ &host_path: launch }).to_string(),
        )
        .unwrap();
        view.update(cx, |app, cx| {
            app.core.update(cx, |core, cx| {
                core.linear_auto.listed_started = None;
                core.list_started_launches(cx);
            });
        });
        eventually(cx, "started launch listing finishes while signed out", |cx| {
            view.read_with(cx, |app, cx| !app.core.read(cx).linear_auto.listing_started)
        });
        let notice = view.read_with(cx, |app, cx| app.core_notice(cx)).unwrap_or_default();
        assert!(!notice.contains(KEY), "{notice}");
        assert!(!notice.contains("secretkey12345"), "{notice}");
        assert_eq!(
            notice,
            "Could not list the worktree of [REDACTED]: [REDACTED] on box is no longer \
             a worktree of this repository."
        );
    }

    /// Ticket pickup making a worktree on a host at a path another repository
    /// had forgets the old repository's pull request state and watch, keeps
    /// pickup's own ticket in memory and in `issue-links.json`, and does not
    /// forget another path that only happens to be in the listing (such as a
    /// locked worktree whose folder is gone).
    #[gpui_kit::test]
    fn keep_on_host_forgets_old_pr_state_only_for_made_worktree_and_keeps_pickup_ticket(
        cx: &mut TestAppContext,
    ) {
        use std::time::{Duration, Instant};

        use tempest_core::hosts::{HostListing, ListedHostWorktree};

        use crate::app_view::ticket_hosts::KeptOnHost;

        let (_scratch, view, cx) = app_on_repo(cx);
        let core = view.read_with(cx, |app, _| app.core.clone());
        let paths = core.read_with(cx, |core, _| core.paths.clone());
        eventually(cx, "pr_watch loaded", |cx| core.read_with(cx, |core, _| core.pr_work.loaded));

        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let listing = |secs, paths: &[(&str, Option<&str>)]| HostListing {
            asked: at(secs),
            answered: at(secs + 1),
            worktrees: paths
                .iter()
                .map(|(p, b)| ListedHostWorktree {
                    path: (*p).to_owned(),
                    branch: b.map(str::to_owned),
                })
                .collect(),
            unsure: Vec::new(),
            moved: None,
            linked: Vec::new(),
        };

        let task = "ssh://box/w/task";
        let locked = "ssh://box/w/locked";
        let pull_task = "https://github.com/o/a/pull/11";
        let pull_locked = "https://github.com/o/a/pull/12";

        let pickup_ticket = ticket("TEM-200", "b/tem-200").to_linked();
        let locked_ticket = ticket("TEM-101", "a/tem-101").to_linked();

        // Seed `issue-links.json` as if pickup has already linked its own
        // ticket `TEM-200` to `task` (and a periodic refresh already read it
        // into `core.issue_links`), while `/a` still owns both `task` and
        // `locked` in `host_folders` with PR state and watches.
        IssueLinkStore::update(&paths, |links| {
            links.set(task, pickup_ticket.clone());
            links.set(locked, locked_ticket.clone());
        })
        .unwrap();

        view.update_in(cx, |app, window, cx| {
            app.core.update(cx, |core, _| {
                core.host_folders = Default::default();
                core.host_folders.bind_machine("box", "ssh-box", "core-box");
                core.host_folders.add_repo(HostRepo {
                    machine: "box".into(),
                    path: "/a".into(),
                    name: "a".into(),
                    local_repo: None,
                    origin: None,
                    managed: false,
                });
                let listed_a = listing(
                    0,
                    &[
                        ("/a", Some("main")),
                        ("/w/task", Some("a-task")),
                        ("/w/locked", Some("a-locked")),
                    ],
                );
                core.host_folders.add_listed("box", "/a", &listed_a);
                core.issue_links.show(IssueLinksOnDisk::read(&paths));
                core.discovered_branch_heads.insert(task.into(), Some("a-task".into()));
                core.discovered_branch_heads.insert(locked.into(), Some("a-locked".into()));
                for (wt, pull) in [(task, pull_task), (locked, pull_locked)] {
                    let watch = core.pr_watch.entry(pull);
                    watch.auto_archive = true;
                    watch.worktree_path = Some(wt.into());
                }
            });
            app.select_worktree(task, window, cx);
            app.select_worktree(locked, window, cx);
        });
        eventually(cx, "old PR states saved in session", |cx| {
            core.update(cx, |core, cx| {
                for (wt, pull) in [(task, pull_task), (locked, pull_locked)] {
                    let open = json!({ "prURL": pull });
                    core.remember_pr(wt, serde_json::from_value(open).unwrap(), cx);
                }
                core.session
                    .as_ref()
                    .is_some_and(|s| s.pr_state(task).is_some() && s.pr_state(locked).is_some())
            })
        });

        let repo_b = HostRepo {
            machine: "box".into(),
            path: "/b".into(),
            name: "b".into(),
            local_repo: None,
            origin: None,
            managed: false,
        };
        let kept_b = KeptOnHost {
            repo: repo_b.clone(),
            on: ("ssh-box".into(), "core-box".into()),
            remote: None,
            clone_remote: None,
            // `/b`'s listing includes both the newly made `/w/task` and a
            // locked `/w/locked` whose folder is gone.
            listed: listing(
                2,
                &[
                    ("/b", Some("main")),
                    ("/w/task", Some("b-task")),
                    ("/w/locked", Some("b-locked")),
                ],
            ),
        };
        let replaced = core.update(cx, |core, cx| core.keep_on_host(task, &kept_b, cx));
        assert!(replaced, "task replaced /a's worktree");
        cx.run_until_parked();

        core.read_with(cx, |core, _| {
            assert_eq!(core.host_folders.find(task).and_then(|f| f.repo.as_deref()), Some("/b"));
            // Old PR state and watch for `task` are gone.
            assert!(!core.discovered_branch_heads.contains_key(task));
            assert!(core.worktree_pr_state(task).is_none());
            assert!(core.session.as_ref().and_then(|s| s.pr_state(task)).is_none());
            let task_watch = core.pr_watch.get(pull_task);
            assert!(!task_watch.auto_archive);
            assert_eq!(task_watch.worktree_path, None);
            // Pickup's own ticket for `task` is preserved in memory.
            assert_eq!(core.issue_links.get(task), Some(&pickup_ticket));

            // `/w/locked` was NOT the made worktree: it stays under `/a` with
            // its PR state, watch, and ticket intact.
            assert_eq!(core.host_folders.find(locked).and_then(|f| f.repo.as_deref()), Some("/a"));
            assert!(core.discovered_branch_heads.contains_key(locked));
            assert!(core.worktree_pr_state(locked).is_some());
            assert!(core.session.as_ref().and_then(|s| s.pr_state(locked)).is_some());
            let locked_watch = core.pr_watch.get(pull_locked);
            assert!(locked_watch.auto_archive);
            assert_eq!(locked_watch.worktree_path.as_deref(), Some(locked));
            assert_eq!(core.issue_links.get(locked), Some(&locked_ticket));
        });
        // And both tickets stay in `issue-links.json` on disk.
        let on_disk = IssueLinkStore::load(&paths);
        assert_eq!(on_disk.get(task), Some(&pickup_ticket));
        assert_eq!(on_disk.get(locked), Some(&locked_ticket));

        // Re-running `keep_on_host` for the same repo `/b` does NOT forget `/b`'s own PR state.
        let pull_b = "https://github.com/o/b/pull/99";
        core.update(cx, |core, cx| {
            core.discovered_branch_heads.insert(task.into(), Some("b-task".into()));
            let watch = core.pr_watch.entry(pull_b);
            watch.auto_archive = true;
            watch.worktree_path = Some(task.into());
            core.remember_pr(task, serde_json::from_value(json!({ "prURL": pull_b })).unwrap(), cx);
            let same_repo = KeptOnHost {
                listed: listing(4, &[("/b", Some("main")), ("/w/task", Some("b-task"))]),
                ..kept_b.clone()
            };
            assert!(!core.keep_on_host(task, &same_repo, cx));
        });
        core.read_with(cx, |core, _| {
            assert!(core.discovered_branch_heads.contains_key(task));
            assert!(core.worktree_pr_state(task).is_some());
            let watch = core.pr_watch.get(pull_b);
            assert!(watch.auto_archive && watch.worktree_path.as_deref() == Some(task));
        });

        // A stale listing from another repo `/c` (asked before `/b`'s `as_of`)
        // does NOT take `task` over and does NOT forget `/b`'s PR watch or state.
        let stale_c = KeptOnHost {
            repo: HostRepo {
                machine: "box".into(),
                path: "/c".into(),
                name: "c".into(),
                local_repo: None,
                origin: None,
                managed: false,
            },
            on: ("ssh-box".into(), "core-box".into()),
            remote: None,
            clone_remote: None,
            listed: listing(1, &[("/c", Some("main")), ("/w/task", Some("c-task"))]),
        };
        let stale_replaced = core.update(cx, |core, cx| core.keep_on_host(task, &stale_c, cx));
        assert!(!stale_replaced);
        core.read_with(cx, |core, _| {
            assert_eq!(core.host_folders.find(task).and_then(|f| f.repo.as_deref()), Some("/b"));
            assert!(core.discovered_branch_heads.contains_key(task));
            assert!(core.worktree_pr_state(task).is_some());
            let watch = core.pr_watch.get(pull_b);
            assert!(watch.auto_archive && watch.worktree_path.as_deref() == Some(task));
        });
    }
}
