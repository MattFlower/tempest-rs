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
/// Changes go through the methods here, which note when they were made. Make one
/// once it is on disk: a reading begun after it is taken at its word.
#[derive(Default)]
pub(super) struct IssueLinks {
    links: BTreeMap<String, LinkedIssue>,
    /// When what is shown was read; none before the first time.
    as_of: Option<Instant>,
    /// The paths whose issue was set or removed here since then, and when.
    changed: HashMap<String, Instant>,
}

impl Deref for IssueLinks {
    type Target = BTreeMap<String, LinkedIssue>;

    fn deref(&self) -> &Self::Target {
        &self.links
    }
}

impl IssueLinks {
    pub fn insert(&mut self, path: String, issue: LinkedIssue) {
        self.changed.insert(path.clone(), Instant::now());
        self.links.insert(path, issue);
    }

    pub fn remove(&mut self, path: &str) -> Option<LinkedIssue> {
        // Also when it has none here: a reading on its way can have one.
        self.changed.insert(path.to_owned(), Instant::now());
        self.links.remove(path)
    }

    /// Remove a worktree's issue again, now that it is off the disk, where it was
    /// removed here before that: a reading begun in between has it still. Another
    /// issue is that of a worktree made at the path since, and stays. Returns
    /// whether it was back.
    pub fn remove_for_good(&mut self, path: &str, issue: Option<&LinkedIssue>) -> bool {
        let shown = self.links.get(path);
        (shown.is_none() || shown == issue) && self.remove(path).is_some()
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
        links.insert("/new".into(), issue(4));
        links.remove("/archived");
        let renamed = links.remove("/old-name").unwrap();
        links.insert("/new-name".into(), renamed);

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
        on_disk(&paths, |disk| disk.set("/task", issue(1)));
        for comes_in_before in [true, false] {
            let mut links = IssueLinks::default();
            links.show(IssueLinksOnDisk::read(&paths));
            let gone = links.remove("/task");
            let mut between = Some(IssueLinksOnDisk::read(&paths));
            if comes_in_before {
                assert!(links.show(between.take().unwrap()), "it is still there");
            }
            assert_eq!(links.remove_for_good("/task", gone.as_ref()), comes_in_before);
            if let Some(late) = between {
                assert!(!links.show(late));
            }
            assert!(links.is_empty(), "{comes_in_before}");

            // The next worktree made there is for another issue.
            links.insert("/task".into(), issue(2));
            assert!(!links.remove_for_good("/task", gone.as_ref()));
            assert!(!links.remove_for_good("/task", None));
            assert_eq!(shown(&links), [("/task", 2)]);
        }
    }
}
