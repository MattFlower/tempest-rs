//! An agent asking Tempest to archive the worktree it works in, and what
//! Tempest answers.
//!
//! The app does the archiving, because only it knows of the scripts
//! running in the Run pane and of editors with unsaved changes, and
//! because what it shows for the worktree goes with it. The two meet in
//! labels on the asking terminal (`tempest_hc::labels::ARCHIVE` and
//! `ARCHIVE_ANSWER`), which carry these as JSON.

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// How long a request stands. The label outlives an app that never saw it,
/// so one found later than this is not acted on.
pub const REQUEST_LIFETIME: Duration = Duration::from_secs(15);

/// How long the asker waits for its answer: longer than its request stands,
/// so that one it gave up on is never carried out.
pub const ANSWER_WAIT: Duration = Duration::from_secs(20);
const _: () = assert!(ANSWER_WAIT.as_secs() >= REQUEST_LIFETIME.as_secs() + 5);

/// How much of a tab's name an answer carries, and how many tabs.
const NAME_CHARS: usize = 80;
const MOST_TABS: usize = 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveRequest {
    /// Its own, for its answer to name.
    pub id: u64,
    /// When it was made, in milliseconds since the epoch.
    pub at: u64,
    /// Archive even though other tabs are busy.
    #[serde(default)]
    pub confirm_busy: bool,
    /// Archive even though changes that are not committed are lost.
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
        u128::from(now_ms.saturating_sub(self.at)) > REQUEST_LIFETIME.as_millis()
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
    pub fn new(label: &str, agent_id: Option<String>, doing: impl Into<String>) -> BusyTab {
        BusyTab { label: label.chars().take(NAME_CHARS).collect(), agent_id, doing: doing.into() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ArchiveVerdict {
    /// It is being archived: every terminal in it, the asking one too, ends now.
    Archiving,
    /// Nothing was done. Asked again with these confirmed, it will be.
    Unconfirmed {
        /// The busy tabs, unless they were confirmed.
        busy_tabs: Vec<BusyTab>,
        /// How many more there are than are listed.
        #[serde(default)]
        more_busy_tabs: usize,
        /// Changes not committed, unless they were confirmed.
        uncommitted_changes: bool,
    },
    /// Nothing was done, and confirming would not change that.
    Refused { reason: String },
}

impl ArchiveVerdict {
    /// What to do about a request, given what archiving would interrupt or lose.
    pub fn on(
        request: &ArchiveRequest,
        mut busy_tabs: Vec<BusyTab>,
        uncommitted_changes: bool,
    ) -> ArchiveVerdict {
        if request.confirm_busy {
            busy_tabs.clear();
        }
        let uncommitted_changes = uncommitted_changes && !request.discard_changes;
        if busy_tabs.is_empty() && !uncommitted_changes {
            return ArchiveVerdict::Archiving;
        }
        let more_busy_tabs = busy_tabs.len().saturating_sub(MOST_TABS);
        busy_tabs.truncate(MOST_TABS);
        ArchiveVerdict::Unconfirmed { busy_tabs, more_busy_tabs, uncommitted_changes }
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

    fn busy(count: usize) -> Vec<BusyTab> {
        (0..count).map(|n| BusyTab::new(&format!("tab {n}"), None, "running make")).collect()
    }

    #[test]
    fn each_thing_in_the_way_is_confirmed_on_its_own() {
        let ask = |confirm_busy, discard_changes| {
            ArchiveRequest::new(confirm_busy, discard_changes, 1_000)
        };
        let on = |request, tabs, changes| ArchiveVerdict::on(&request, busy(tabs), changes);

        assert_eq!(on(ask(false, false), 0, false), ArchiveVerdict::Archiving);
        // Both are said at once, so that asking again once is enough.
        assert_eq!(
            on(ask(false, false), 1, true),
            ArchiveVerdict::Unconfirmed {
                busy_tabs: busy(1),
                more_busy_tabs: 0,
                uncommitted_changes: true
            }
        );
        // Confirming one says nothing of the other.
        assert_eq!(
            on(ask(true, false), 1, true),
            ArchiveVerdict::Unconfirmed {
                busy_tabs: vec![],
                more_busy_tabs: 0,
                uncommitted_changes: true
            }
        );
        assert_eq!(
            on(ask(false, true), 1, true),
            ArchiveVerdict::Unconfirmed {
                busy_tabs: busy(1),
                more_busy_tabs: 0,
                uncommitted_changes: false
            }
        );
        assert_eq!(on(ask(true, true), 1, true), ArchiveVerdict::Archiving);
    }

    #[test]
    fn an_answer_stays_small_enough_for_a_label() {
        let mut tabs = busy(MOST_TABS + 3);
        tabs[0] = BusyTab::new(&"é".repeat(500), Some("a-1".into()), "working");
        let verdict = ArchiveVerdict::on(&ArchiveRequest::default(), tabs, false);
        let ArchiveVerdict::Unconfirmed { busy_tabs, more_busy_tabs, .. } = &verdict else {
            panic!("busy tabs are in the way");
        };
        assert_eq!((busy_tabs.len(), *more_busy_tabs), (MOST_TABS, 3));
        assert_eq!(busy_tabs[0].label.chars().count(), NAME_CHARS);

        let answer = ArchiveAnswer { id: 7, verdict };
        assert_eq!(from_label::<ArchiveAnswer>(&to_label(&answer)), Some(answer));
        assert_eq!(from_label::<ArchiveAnswer>(""), None);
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
    }
}
