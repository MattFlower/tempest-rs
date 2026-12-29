//! Which issue each worktree was made for, as it is shown. What counts is on
//! disk (`issue-links.json`), where the `tempest` command line changes it too, so
//! it is read again every few seconds, in the background. By the time a reading
//! gets here, a link can have been added or removed that it does not know of.

use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;
use std::time::Instant;

use parking_lot::Mutex;
use tempest_core::config::Paths;
use tempest_core::issue::{IssueLinkStore, LinkedIssue};

/// The issues of worktrees by path, as they were on disk at one time.
pub(crate) struct IssueLinksOnDisk {
    as_of: Instant,
    links: BTreeMap<String, LinkedIssue>,
}

impl IssueLinksOnDisk {
    pub fn read(paths: &Paths) -> Self {
        static READING: Mutex<()> = Mutex::new(());
        // One at a time, so that of two readings the later has what is newer.
        let _guard = READING.lock();
        // Before it is read: it can lack what changes from here on.
        let as_of = Instant::now();
        Self { as_of, links: IssueLinkStore::load(paths).all().clone() }
    }
}

/// The issues of worktrees by path, as they are shown. Read it as the map it is.
/// A change made on disk is made here as of when it was there: neither what was
/// read before it nor word of it that comes in late undoes anything newer.
#[derive(Default)]
pub(super) struct IssueLinks {
    links: BTreeMap<String, LinkedIssue>,
    /// When what is shown was read; none before the first time.
    as_of: Option<Instant>,
    /// The paths whose issue was set or removed on disk since then, and when.
    changed: HashMap<String, Instant>,
}

impl Deref for IssueLinks {
    type Target = BTreeMap<String, LinkedIssue>;

    fn deref(&self) -> &Self::Target {
        &self.links
    }
}

impl IssueLinks {
    /// Whether what is known of a path is from later than `at`.
    fn is_newer(&self, path: &str, at: Instant) -> bool {
        self.as_of.max(self.changed.get(path).copied()).is_some_and(|known| known > at)
    }

    /// A worktree's issue was on disk at `at`.
    pub fn insert_as_of(&mut self, path: String, issue: LinkedIssue, at: Instant) {
        if !self.is_newer(&path, at) {
            self.changed.insert(path.clone(), at);
            self.links.insert(path, issue);
        }
    }

    /// A worktree's issue was off the disk at `at`. Returns whether it was shown.
    pub fn remove_as_of(&mut self, path: &str, at: Instant) -> bool {
        if self.is_newer(path, at) {
            return false;
        }
        self.changed.insert(path.to_owned(), at);
        self.links.remove(path).is_some()
    }

    /// A worktree was at another path at `at`, on disk with this issue, if any.
    /// What is shown for it can be another, or none yet.
    pub fn move_as_of(&mut self, old: &str, new: &str, issue: Option<LinkedIssue>, at: Instant) {
        self.remove_as_of(old, at);
        if let Some(issue) = issue {
            self.insert_as_of(new.to_owned(), issue, at);
        }
    }

    /// Stop showing an issue that has yet to go from the disk. Until it has
    /// ([`Self::remove_as_of`]), it is back once that is read again.
    pub fn remove(&mut self, path: &str) -> Option<LinkedIssue> {
        self.links.remove(path)
    }

    #[cfg(test)]
    pub fn insert(&mut self, path: String, issue: LinkedIssue) {
        self.insert_as_of(path, issue, Instant::now());
    }

    /// Show what was read, except for the paths changed here since it was, and
    /// unless what is shown was read later. Returns whether anything changed.
    pub fn show(&mut self, read: IssueLinksOnDisk) -> bool {
        let IssueLinksOnDisk { as_of, mut links } = read;
        if self.as_of.is_some_and(|shown| as_of < shown) {
            return false;
        }
        self.as_of = Some(as_of);
        self.changed.retain(|_, at| *at > as_of);
        for path in self.changed.keys() {
            match self.links.get(path) {
                Some(issue) => links.insert(path.clone(), issue.clone()),
                None => links.remove(path),
            };
        }
        let changed = links != self.links;
        self.links = links;
        changed
    }
}

/// As if they had been there from the start.
#[cfg(test)]
impl From<BTreeMap<String, LinkedIssue>> for IssueLinks {
    fn from(links: BTreeMap<String, LinkedIssue>) -> Self {
        Self { links, ..Self::default() }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempest_core::issue::IssueSource;

    use super::*;

    fn issue(number: u64) -> LinkedIssue {
        LinkedIssue {
            source: IssueSource::Linear,
            number,
            title: "Task".into(),
            url: format!("https://linear.app/tempest-rs/issue/TEM-{number}"),
            repo_slug: None,
            identifier: Some(format!("TEM-{number}")),
        }
    }

    fn on_disk(paths: &Paths, change: impl FnOnce(&mut IssueLinkStore)) {
        IssueLinkStore::update(paths, change).unwrap();
    }

    /// What is shown, as (path, number).
    fn shown(links: &IssueLinks) -> Vec<(&str, u64)> {
        links.iter().map(|(path, issue)| (path.as_str(), issue.number)).collect()
    }

    #[test]
    fn a_reading_that_comes_in_late_undoes_nothing_changed_here_since() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        on_disk(&paths, |disk| {
            disk.set("/archived", issue(1));
            disk.set("/old-name", issue(2));
        });
        let mut links = IssueLinks::default();
        assert!(links.show(IssueLinksOnDisk::read(&paths)));

        // Another process links one, which this reading is the first to have.
        on_disk(&paths, |disk| disk.set("/theirs", issue(3)));
        let late = IssueLinksOnDisk::read(&paths);
        on_disk(&paths, |disk| {
            disk.set("/new", issue(4));
            disk.remove("/archived");
            disk.migrate("/old-name", "/new-name");
        });
        let at = Instant::now();
        links.insert_as_of("/new".into(), issue(4), at);
        links.remove_as_of("/archived", at);
        links.move_as_of("/old-name", "/new-name", Some(issue(2)), at);

        assert!(links.show(late), "what else it has is shown");
        let all = [("/new", 4), ("/new-name", 2), ("/theirs", 3)];
        assert_eq!(shown(&links), all);
        // The next has all of it, and there is nothing left to hold against it.
        assert!(!links.show(IssueLinksOnDisk::read(&paths)));
        assert_eq!(shown(&links), all);
        assert!(links.changed.is_empty());
        on_disk(&paths, |disk| {
            disk.remove("/new");
            disk.set("/archived", issue(5));
        });
        assert!(links.show(IssueLinksOnDisk::read(&paths)));
        assert_eq!(shown(&links), [("/archived", 5), ("/new-name", 2), ("/theirs", 3)]);
    }

    #[test]
    fn the_later_of_two_readings_is_shown() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let earlier = IssueLinksOnDisk::read(&paths);
        on_disk(&paths, |disk| disk.set("/task", issue(1)));
        let mut links = IssueLinks::default();
        assert!(links.show(IssueLinksOnDisk::read(&paths)));
        assert!(!links.show(earlier));
        assert_eq!(shown(&links), [("/task", 1)]);
    }

    #[test]
    fn an_issue_read_before_it_was_off_the_disk_goes_again() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        for comes_in_before in [true, false] {
            on_disk(&paths, |disk| disk.set("/task", issue(1)));
            let mut links = IssueLinks::default();
            links.show(IssueLinksOnDisk::read(&paths));
            links.remove("/task");
            let mut between = Some(IssueLinksOnDisk::read(&paths));
            on_disk(&paths, |disk| {
                disk.remove("/task");
            });
            let at = Instant::now();
            if comes_in_before {
                assert!(links.show(between.take().unwrap()), "it was still there");
            }
            assert_eq!(links.remove_as_of("/task", at), comes_in_before);
            if let Some(late) = between {
                assert!(!links.show(late));
            }
            assert!(links.is_empty(), "{comes_in_before}");
        }
    }

    /// Also when it is for the same issue, as when a ticket is started afresh.
    #[test]
    fn an_issue_linked_after_the_one_before_it_was_off_the_disk_stays() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        let unlinked = || {
            on_disk(&paths, |disk| disk.set("/task", issue(1)));
            let mut links = IssueLinks::default();
            links.show(IssueLinksOnDisk::read(&paths));
            links.remove("/task");
            on_disk(&paths, |disk| {
                disk.remove("/task");
            });
            let at = Instant::now();
            on_disk(&paths, |disk| disk.set("/task", issue(1)));
            (links, at)
        };
        // Set here since.
        let (mut links, at) = unlinked();
        links.insert_as_of("/task".into(), issue(1), Instant::now());
        assert!(!links.remove_as_of("/task", at));
        assert_eq!(shown(&links), [("/task", 1)]);
        // Read since, and shown before this or after.
        let (mut links, at) = unlinked();
        links.show(IssueLinksOnDisk::read(&paths));
        assert!(!links.remove_as_of("/task", at));
        assert_eq!(shown(&links), [("/task", 1)]);
        let (mut links, at) = unlinked();
        let late = IssueLinksOnDisk::read(&paths);
        assert!(!links.remove_as_of("/task", at));
        assert!(links.show(late));
        assert_eq!(shown(&links), [("/task", 1)]);
    }

    /// The app can hear of a change after another that was made later.
    #[test]
    fn a_change_that_is_heard_of_late_undoes_nothing_newer() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path());
        // A ticket was picked up, and its worktree archived before word of it.
        let mut links = IssueLinks::default();
        let (linked, unlinked) = (Instant::now(), Instant::now());
        links.remove_as_of("/task", unlinked + Duration::from_nanos(1));
        links.insert_as_of("/task".into(), issue(1), linked);
        assert!(links.is_empty());

        // Or renamed before word of it.
        let mut links = IssueLinks::default();
        let (linked, moved) = (Instant::now(), Instant::now() + Duration::from_nanos(1));
        links.move_as_of("/old", "/new", Some(issue(1)), moved);
        links.insert_as_of("/old".into(), issue(1), linked);
        assert_eq!(shown(&links), [("/new", 1)]);

        // One that is renamed had been made again for another issue since it was
        // read. A refresh reads that before the app hears of it, or after.
        for comes_in_before in [true, false] {
            on_disk(&paths, |disk| {
                disk.remove("/new");
                disk.set("/old", issue(1));
            });
            let mut links = IssueLinks::default();
            links.show(IssueLinksOnDisk::read(&paths));
            on_disk(&paths, |disk| {
                disk.set("/old", issue(2));
                disk.migrate("/old", "/new");
            });
            let moved = Instant::now();
            let mut read = Some(IssueLinksOnDisk::read(&paths));
            if comes_in_before {
                links.show(read.take().unwrap());
            }
            links.move_as_of("/old", "/new", Some(issue(2)), moved);
            assert_eq!(shown(&links), [("/new", 2)], "{comes_in_before}");
            if let Some(late) = read {
                assert!(!links.show(late));
            }
        }
    }
}
