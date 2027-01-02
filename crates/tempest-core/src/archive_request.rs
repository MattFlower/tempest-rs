//! An agent asking Tempest to archive the worktree it works in, and what
//! Tempest answers.
//!
//! The app does the archiving, because only it knows of the scripts
//! running in the Run pane and of editors with unsaved changes, and
//! because what it shows for the worktree goes with it. The two meet in
//! labels on the asking terminal (`tempest_hc::labels::ARCHIVE` and
//! `ARCHIVE_ANSWER`), which carry these as JSON.
//!
//! A confirmation counts only for what an earlier answer told the same
//! terminal ([`ArchiveReport`]), so that nothing is ended or deleted that
//! neither the agent nor the user knew of.

use std::collections::HashSet;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::redact::{SharedSecrets, without_secrets_in_plain_output};

/// How long a request stands. The label outlives an app that never saw it,
/// so one found later than this is not acted on.
pub const REQUEST_LIFETIME: Duration = Duration::from_secs(15);

/// How long the asker waits for its answer: longer than its request stands,
/// so that one it gave up on is never carried out.
pub const ANSWER_WAIT: Duration = Duration::from_secs(20);
const _: () = assert!(ANSWER_WAIT.as_secs() >= REQUEST_LIFETIME.as_secs() + 5);

/// The same for a worktree on an SSH host, whose git is asked over the line to
/// it. Less than the minute after which some agents give up on a tool.
pub const HOST_REQUEST_LIFETIME: Duration = Duration::from_secs(40);
pub const HOST_ANSWER_WAIT: Duration = Duration::from_secs(50);
const _: () = assert!(HOST_ANSWER_WAIT.as_secs() >= HOST_REQUEST_LIFETIME.as_secs() + 5);

/// How long what an answer told can be confirmed: a few minutes, for the
/// agent to ask the user.
pub const REPORT_LIFETIME: Duration = Duration::from_secs(5 * 60);

/// How much of a tab's name an answer carries, how many tabs, and how much
/// of an error.
const NAME_CHARS: usize = 80;
const MOST_TABS: usize = 20;
const ERROR_CHARS: usize = 300;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveRequest {
    /// Its own, for its answer to name.
    pub id: u64,
    /// When it was made, in milliseconds since the epoch, by the clock of the
    /// machine the asking agent runs on.
    pub at: u64,
    /// Archive even though other tabs are busy, those it has been told of.
    #[serde(default)]
    pub confirm_busy: bool,
    /// Archive even though changes that are not committed are lost, if it
    /// has been told of them.
    #[serde(default)]
    pub discard_changes: bool,
}

impl ArchiveRequest {
    pub fn new(confirm_busy: bool, discard_changes: bool, now_ms: u64) -> ArchiveRequest {
        let id = uuid::Uuid::new_v4().as_u64_pair().1;
        ArchiveRequest { id, at: now_ms, confirm_busy, discard_changes }
    }

    /// Whether it is too old to act on.
    pub fn has_lapsed(&self, now_ms: u64) -> bool {
        self.is_older_than(REQUEST_LIFETIME, now_ms)
    }

    /// [`Self::has_lapsed`] for one made on an SSH host. `host_now_ms` is what
    /// time it is there: its clock can be minutes off from the one here, and a
    /// request would never lapse, or at once.
    pub fn has_lapsed_on_host(&self, host_now_ms: u64) -> bool {
        self.is_older_than(HOST_REQUEST_LIFETIME, host_now_ms)
    }

    fn is_older_than(&self, lifetime: Duration, now_ms: u64) -> bool {
        u128::from(now_ms.saturating_sub(self.at)) > lifetime.as_millis()
    }
}

/// A tab that archiving would interrupt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BusyTab {
    /// What the tab is called.
    pub label: String,
    /// The agent in it, for the tools that take one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// What it is doing, such as `working` or `running cargo`.
    pub doing: String,
}

impl BusyTab {
    /// One on its own, as another tab's agent is told of it ([`Self::without_secrets`]).
    pub fn new(label: &str, agent_id: Option<String>, doing: impl Into<String>) -> BusyTab {
        let tab = BusyTab { label: label.to_owned(), agent_id, doing: doing.into() };
        tab.without(&SharedSecrets::told_in(&tab.texts().collect::<Vec<_>>()))
    }

    /// Busy tabs as another tab's agent is told of them: without secrets, also those
    /// that only another of them gives away, or what is `beside` them.
    pub fn without_secrets(tabs: Vec<BusyTab>, beside: &[&str]) -> Vec<BusyTab> {
        let texts = tabs.iter().flat_map(BusyTab::texts).chain(beside.iter().copied());
        let told = SharedSecrets::told_in(&texts.collect::<Vec<_>>());
        tabs.iter().map(|tab| tab.without(&told)).collect()
    }

    fn texts(&self) -> impl Iterator<Item = &str> {
        [self.label.as_str(), &self.doing].into_iter().chain(self.agent_id.as_deref())
    }

    fn without(&self, told: &SharedSecrets) -> BusyTab {
        let shown = |text: &str| told.hide_in_name(text).chars().take(NAME_CHARS).collect();
        BusyTab {
            label: shown(&self.label),
            // Of no use with something left out.
            agent_id: self.agent_id.clone().filter(|id| told.hide_in_name(id) == *id),
            doing: shown(&self.doing),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ArchiveVerdict {
    /// It is being archived: every terminal in it, the asking one too, ends now.
    Archiving,
    /// Nothing was done. Asked again with these confirmed, it will be.
    Unconfirmed {
        /// The busy tabs, but for those whose confirmation counted.
        busy_tabs: Vec<BusyTab>,
        /// How many more there are than are listed.
        #[serde(default)]
        more_busy_tabs: usize,
        /// Changes not committed, unless their confirmation counted.
        uncommitted_changes: bool,
        /// Why it could not be told whether there are any. There may be, so
        /// `uncommitted_changes` is set too.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes_unknown: Option<String>,
        /// Commits or stashes in a submodule that may be nowhere else, unless
        /// their confirmation counted.
        #[serde(default)]
        submodule_commits: bool,
    },
    /// Nothing was done, and confirming would not change that.
    Refused { reason: String },
}

/// What a terminal has been told is in the way of archiving its worktree,
/// which is all it can confirm. The app keeps the last one of each terminal,
/// and goes by it only if the answer that told it was read. Started again it
/// has none, and so tells once more.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveReport {
    /// When it was told, in milliseconds since the epoch.
    at: u64,
    /// The IDs of the busy tabs. What each was doing is left out: it changes
    /// all the time, and asking again for that might never end.
    busy_tabs: HashSet<String>,
    uncommitted_changes: bool,
    submodule_commits: bool,
}

impl ArchiveReport {
    /// Whether it is recent enough to be confirmed. One from the future is
    /// not: the clock was set back, and its age cannot be told.
    fn stands(&self, now_ms: u64) -> bool {
        now_ms
            .checked_sub(self.at)
            .is_some_and(|age| u128::from(age) <= REPORT_LIFETIME.as_millis())
    }

    /// Whether `request` confirms losing changes that it told of, which goes
    /// for more of them as well.
    pub fn confirms_loss(&self, request: &ArchiveRequest, now_ms: u64) -> bool {
        self.stands(now_ms) && request.discard_changes && self.uncommitted_changes
    }

    /// As [`Self::confirms_loss`], for commits in a submodule.
    pub fn confirms_submodules(&self, request: &ArchiveRequest, now_ms: u64) -> bool {
        self.stands(now_ms) && request.discard_changes && self.submodule_commits
    }
}

/// Clean and bound an error explaining why uncommitted changes could not be
/// checked. Callers with a UI thread can run this on a background thread
/// before passing the result to [`ArchiveVerdict::on`].
pub fn clean_changes_error(error: &str) -> String {
    without_secrets_in_plain_output(error).trim().chars().take(ERROR_CHARS).collect()
}

impl ArchiveVerdict {
    /// A refusal whose reason has been stripped of secrets and terminal escape
    /// sequences before it is written to a label or returned to an agent.
    pub fn refused(reason: impl AsRef<str>) -> ArchiveVerdict {
        ArchiveVerdict::Refused {
            reason: without_secrets_in_plain_output(reason.as_ref()).trim().to_owned(),
        }
    }

    /// What to do about a request, given what archiving would interrupt or
    /// lose and what the asking terminal was `told` before. Also what it has
    /// been told once it has this answer.
    ///
    /// Each busy tab comes with an ID that stays its own while it is open.
    /// `uncommitted_changes` is an error where that could not be told.
    pub fn on(
        request: &ArchiveRequest,
        told: &ArchiveReport,
        busy_tabs: Vec<(String, BusyTab)>,
        uncommitted_changes: Result<bool, String>,
        submodule_commits: bool,
        now_ms: u64,
    ) -> (ArchiveVerdict, ArchiveReport) {
        let stands = told.stands(now_ms);
        let (confirmed, mut unconfirmed): (Vec<_>, Vec<_>) = busy_tabs
            .into_iter()
            .partition(|(id, _)| stands && request.confirm_busy && told.busy_tabs.contains(id));
        let more_busy_tabs = unconfirmed.len().saturating_sub(MOST_TABS);
        unconfirmed.truncate(MOST_TABS);
        let may_lose = uncommitted_changes != Ok(false);
        // What was confirmed stays so for the next request, which has to
        // confirm it along with the rest. Were it to age on its own, a user
        // slow to answer could be asked about one thing after another for ever.
        let report = ArchiveReport {
            at: now_ms,
            busy_tabs: confirmed.iter().chain(&unconfirmed).map(|(id, _)| id.clone()).collect(),
            uncommitted_changes: may_lose,
            submodule_commits,
        };
        let loses = may_lose && !told.confirms_loss(request, now_ms);
        let submodule_commits = submodule_commits && !told.confirms_submodules(request, now_ms);
        if unconfirmed.is_empty() && !loses && !submodule_commits {
            return (ArchiveVerdict::Archiving, report);
        }
        let changes_unknown =
            uncommitted_changes.err().filter(|_| loses).map(|error| clean_changes_error(&error));
        let verdict = ArchiveVerdict::Unconfirmed {
            busy_tabs: unconfirmed.into_iter().map(|(_, tab)| tab).collect(),
            more_busy_tabs,
            uncommitted_changes: loses,
            changes_unknown,
            submodule_commits,
        };
        (verdict, report)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveAnswer {
    /// The request it answers.
    pub id: u64,
    #[serde(flatten)]
    pub verdict: ArchiveVerdict,
}

/// A request or an answer, as its label carries it.
pub fn to_label(value: &impl Serialize) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// Read one back; `None` for anything else.
pub fn from_label<T: DeserializeOwned>(label: &str) -> Option<T> {
    serde_json::from_str(label).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;
    const LIFETIME: u64 = REPORT_LIFETIME.as_millis() as u64;

    fn ask(confirm_busy: bool, discard_changes: bool) -> ArchiveRequest {
        ArchiveRequest::new(confirm_busy, discard_changes, NOW)
    }

    /// Busy tabs with these IDs, each named after its own.
    fn busy(ids: &[&str]) -> Vec<(String, BusyTab)> {
        ids.iter().map(|id| ((*id).to_owned(), BusyTab::new(id, None, "running make"))).collect()
    }

    /// An answer that names these.
    fn unconfirmed(ids: &[&str], uncommitted_changes: bool) -> ArchiveVerdict {
        ArchiveVerdict::Unconfirmed {
            busy_tabs: busy(ids).into_iter().map(|(_, tab)| tab).collect(),
            more_busy_tabs: 0,
            uncommitted_changes,
            changes_unknown: None,
            submodule_commits: false,
        }
    }

    #[test]
    fn a_confirmation_counts_only_for_what_was_told() {
        let nothing = ArchiveReport::default();
        for (confirm_busy, discard_changes) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let request = ask(confirm_busy, discard_changes);
            let first = |ids: &[&str], changes| {
                ArchiveVerdict::on(&request, &nothing, busy(ids), Ok(changes), false, NOW).0
            };
            // With nothing in the way there is nothing to confirm.
            assert_eq!(first(&[], false), ArchiveVerdict::Archiving);
            // Both are said at once, so that asking again once is enough.
            assert_eq!(first(&["a"], true), unconfirmed(&["a"], true));
            assert_eq!(first(&["a"], false), unconfirmed(&["a"], false));
            assert_eq!(first(&[], true), unconfirmed(&[], true));
        }

        let (_, told) =
            ArchiveVerdict::on(&ask(true, true), &nothing, busy(&["a"]), Ok(true), false, NOW);
        let second =
            |request| ArchiveVerdict::on(&request, &told, busy(&["a"]), Ok(true), false, NOW + 1);
        assert_eq!(second(ask(true, true)).0, ArchiveVerdict::Archiving);
        // Confirming one says nothing of the other.
        assert_eq!(second(ask(false, false)).0, unconfirmed(&["a"], true));
        assert_eq!(second(ask(false, true)).0, unconfirmed(&["a"], false));
        let (verdict, told) = second(ask(true, false));
        assert_eq!(verdict, unconfirmed(&[], true));
        // That answer did not name the tab, but the next request confirms it again.
        let third =
            ArchiveVerdict::on(&ask(true, true), &told, busy(&["a"]), Ok(true), false, NOW + 2);
        assert_eq!(third.0, ArchiveVerdict::Archiving);

        // Changes made since the worktree was told to have none.
        let (_, told) =
            ArchiveVerdict::on(&ask(true, true), &nothing, busy(&["a"]), Ok(false), false, NOW);
        let second =
            ArchiveVerdict::on(&ask(true, true), &told, busy(&["a"]), Ok(true), false, NOW);
        assert_eq!(second.0, unconfirmed(&[], true));
    }

    #[test]
    fn commits_in_a_submodule_are_confirmed_apart_from_changes() {
        let sure = ask(false, true);
        let on = |told: &ArchiveReport, changes, commits| {
            ArchiveVerdict::on(&sure, told, vec![], Ok(changes), commits, NOW)
        };
        let (_, told) = on(&ArchiveReport::default(), true, false);
        let (verdict, told) = on(&told, true, true);
        let ArchiveVerdict::Unconfirmed { uncommitted_changes, submodule_commits, .. } = verdict
        else {
            panic!("it was not told of the commits");
        };
        assert!(submodule_commits && !uncommitted_changes);
        assert_eq!(on(&told, true, true).0, ArchiveVerdict::Archiving);
    }

    #[test]
    fn only_tabs_that_got_busy_since_are_asked_about_again() {
        let sure = ask(true, false);
        let on = |told: &ArchiveReport, tabs| {
            ArchiveVerdict::on(&sure, told, tabs, Ok(false), false, NOW)
        };
        let (_, told) = on(&ArchiveReport::default(), busy(&["a", "b"]));

        // The same tab at something else, and one that is done.
        let other = vec![("a".to_owned(), BusyTab::new("a", None, "running cargo"))];
        assert_eq!(on(&told, other).0, ArchiveVerdict::Archiving);

        let (verdict, told) = on(&told, busy(&["a", "b", "c"]));
        assert_eq!(verdict, unconfirmed(&["c"], false));
        assert_eq!(on(&told, busy(&["a", "b", "c"])).0, ArchiveVerdict::Archiving);
    }

    #[test]
    fn what_was_told_can_be_confirmed_for_a_few_minutes() {
        let sure = ask(true, true);
        let on = |told: &ArchiveReport, now| {
            ArchiveVerdict::on(&sure, told, busy(&["a"]), Ok(true), false, now)
        };
        let (_, told) = on(&ArchiveReport::default(), NOW);
        assert_eq!(on(&told, NOW + LIFETIME).0, ArchiveVerdict::Archiving);
        let (verdict, again) = on(&told, NOW + LIFETIME + 1);
        assert_eq!(verdict, unconfirmed(&["a"], true));
        assert_eq!(on(&again, NOW + LIFETIME + 2).0, ArchiveVerdict::Archiving);
        // How old it is cannot be told after the clock was set back.
        assert_eq!(on(&told, NOW - 1).0, unconfirmed(&["a"], true));

        // A tab confirmed in time is not asked about again for having been
        // told of before the others.
        let late = NOW + LIFETIME - 1;
        let (verdict, told) =
            ArchiveVerdict::on(&sure, &told, busy(&["a", "b"]), Ok(true), false, late);
        assert_eq!(verdict, unconfirmed(&["b"], false));
        let third =
            ArchiveVerdict::on(&sure, &told, busy(&["a", "b"]), Ok(true), false, late + LIFETIME);
        assert_eq!(third.0, ArchiveVerdict::Archiving);
    }

    #[test]
    fn changes_that_cannot_be_told_of_may_be_there() {
        let unknown = || Err(format!("fatal: {}\n", "é".repeat(500)));
        let on = |request, told: &ArchiveReport, changes| {
            ArchiveVerdict::on(&request, told, vec![], changes, false, NOW)
        };
        let (verdict, told) = on(ask(false, true), &ArchiveReport::default(), unknown());
        let ArchiveVerdict::Unconfirmed { uncommitted_changes: true, changes_unknown, .. } =
            verdict
        else {
            panic!("there may be changes, not {verdict:?}");
        };
        let error = changes_unknown.unwrap();
        assert!(error.starts_with("fatal: é") && error.chars().count() == ERROR_CHARS, "{error}");
        // Losing whatever is there was agreed to.
        assert_eq!(on(ask(false, true), &told, unknown()).0, ArchiveVerdict::Archiving);
        assert_eq!(on(ask(false, true), &told, Ok(true)).0, ArchiveVerdict::Archiving);
        assert_ne!(on(ask(true, false), &told, unknown()).0, ArchiveVerdict::Archiving);
    }

    #[test]
    fn changes_unknown_and_refusals_redact_secrets_before_truncating() {
        let ghp = "ghp_0123456789abcdef0123456789abcdef0123";
        let prefix = "x".repeat(ERROR_CHARS - 12);
        let cases: &[(&str, &[&str], &str)] = &[
            (
                "fatal: authentication failed: Bearer sample-value\n",
                &["sample-value"],
                "fatal: authentication failed: Bearer …",
            ),
            (
                "fatal: Authorization: Basic dXNlcjpwYXNz; GITHUB_TOKEN=tok-secret-99\n",
                &["dXNlcjpwYXNz", "tok-secret-99"],
                "Authorization: Basic …",
            ),
            (
                "fatal: https:\x1b[31m//build:s3\rcret@forge.test/config",
                &["build:", "s3", "cret", "\x1b"],
                "https://…@forge.test/config",
            ),
            (
                "fatal: https:\r//build:s3cret@forge.test/config",
                &["build:", "s3cret", "\r"],
                "https:\n//…@forge.test/config",
            ),
            (
                r#"{"remote":"https\u003a//build:s3cret@forge.test/repo"}"#,
                &["build:", "s3cret"],
                r#"https\u003a//…@forge.test/repo"#,
            ),
        ];
        for &(raw, forbidden, expected) in cases {
            let (verdict, _) = ArchiveVerdict::on(
                &ask(false, false),
                &ArchiveReport::default(),
                vec![],
                Err(raw.to_owned()),
                false,
                NOW,
            );
            let label = to_label(&ArchiveAnswer { id: 1, verdict: verdict.clone() });
            let ArchiveVerdict::Unconfirmed { changes_unknown: Some(error), .. } = verdict else {
                panic!("expected changes_unknown for {raw:?}");
            };
            for secret in forbidden {
                assert!(!error.contains(secret), "leaked {secret:?} in {error:?}");
                assert!(!label.contains(secret), "leaked {secret:?} in label {label:?}");
            }
            assert!(error.contains(expected), "{error:?}");
        }

        // Secrets starting right before the 300-character truncation boundary
        // must be redacted before truncating so half an address or token cannot
        // survive unrecognized.
        for (raw, forbidden) in [
            (format!("{prefix} https://build:s3cret@forge.test/config"), &["build:", "s3cret"][..]),
            (format!("{prefix} Bearer sample-value-secret"), &["sample-value"][..]),
            (format!("{prefix} {ghp}"), &["ghp_0123", ghp][..]),
        ] {
            let (verdict, _) = ArchiveVerdict::on(
                &ask(false, false),
                &ArchiveReport::default(),
                vec![],
                Err(raw),
                false,
                NOW,
            );
            let label = to_label(&ArchiveAnswer { id: 2, verdict: verdict.clone() });
            let ArchiveVerdict::Unconfirmed { changes_unknown: Some(error), .. } = verdict else {
                panic!("expected changes_unknown");
            };
            assert!(error.chars().count() <= ERROR_CHARS, "{error}");
            for secret in forbidden {
                assert!(!error.contains(secret), "leaked {secret:?} in {error:?}");
                assert!(!label.contains(secret), "leaked {secret:?} in label {label:?}");
            }
        }

        let refused = ArchiveVerdict::refused(
            "could not inspect https:\x1b[31m//build:s3cret@forge.test/wt (Bearer sample-value)",
        );
        let label = to_label(&ArchiveAnswer { id: 3, verdict: refused.clone() });
        let ArchiveVerdict::Refused { reason } = refused else {
            panic!("expected Refused");
        };
        for secret in ["build:", "s3cret", "sample-value", "\x1b"] {
            assert!(!reason.contains(secret), "leaked {secret:?} in {reason:?}");
            assert!(!label.contains(secret), "leaked {secret:?} in label {label:?}");
        }
        assert!(reason.contains("https://…@forge.test/wt"), "{reason}");
        assert!(reason.contains("Bearer …"), "{reason}");
    }

    #[test]
    fn an_answer_stays_small_enough_for_a_label() {
        let ids: Vec<String> = (0..MOST_TABS + 3).map(|n| format!("tab {n}")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut tabs = busy(&ids);
        // A tab's name can have a password in it, which is not for another agent.
        let named = BusyTab::new("deploy PASSWORD=orchid-4827", None, "working");
        assert!(named.label.starts_with("deploy PASSWORD="), "{}", named.label);
        assert!(!named.label.contains("4827"), "{}", named.label);
        let joined = BusyTab::new("deploy_ptk_example4827", None, "working");
        assert_eq!(joined.label, "deploy_…");
        // Nor do the program in it and its ID tell one.
        let id = Some("ptk_example4827".to_owned());
        let program = BusyTab::new("orchid-4827", id, "running PASSWORD=orchid-4827");
        assert!(!format!("{program:?}").contains("4827"), "{program:?}");
        let after = format!("{} PASSWORD=orchid-4827", "x".repeat(NAME_CHARS - 12));
        assert!(!BusyTab::new(&after, None, "working").label.contains("or"));
        tabs[0].1 = BusyTab::new(&"é".repeat(500), Some("a-1".into()), "working");
        let sure = ask(true, false);
        let on = |told: &ArchiveReport| {
            ArchiveVerdict::on(&sure, told, tabs.clone(), Ok(false), false, NOW)
        };
        let (verdict, told) = on(&ArchiveReport::default());
        let ArchiveVerdict::Unconfirmed { busy_tabs, more_busy_tabs, .. } = &verdict else {
            panic!("busy tabs are in the way");
        };
        assert_eq!((busy_tabs.len(), *more_busy_tabs), (MOST_TABS, 3));
        assert_eq!(busy_tabs[0].label.chars().count(), NAME_CHARS);

        let answer = ArchiveAnswer { id: 7, verdict };
        assert_eq!(from_label::<ArchiveAnswer>(&to_label(&answer)), Some(answer));
        assert_eq!(from_label::<ArchiveAnswer>(""), None);

        // Those it left out were not told of. They are next.
        let (verdict, told) = on(&told);
        assert_eq!(verdict, unconfirmed(&ids[MOST_TABS..], false));
        assert_eq!(on(&told).0, ArchiveVerdict::Archiving);
    }

    #[test]
    fn a_request_lapses() {
        let request = ArchiveRequest::new(true, false, 1_000);
        assert_ne!(request.id, ArchiveRequest::new(true, false, 1_000).id, "each is its own");
        assert_eq!(from_label::<ArchiveRequest>(&to_label(&request)), Some(request));
        assert!(!request.has_lapsed(1_000));
        assert!(!request.has_lapsed(16_000));
        assert!(request.has_lapsed(16_001));
        // A clock set back does not lapse it.
        assert!(!request.has_lapsed(0));
        // On a host there is more time, as it is asked over the line to it.
        assert!(!request.has_lapsed_on_host(41_000));
        assert!(request.has_lapsed_on_host(41_001));
    }
}
