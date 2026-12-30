//! Doing each thing a phone asks for once, however often it asks
//! (docs/companion-api.md, "Never twice").
//!
//! Only ids, hashes and outcomes are kept, never what was typed.

use std::collections::HashMap;
use std::future::Future;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::watch;

/// How long an id is kept at least.
pub const KEEP: Duration = Duration::from_secs(60 * 60);
/// How many one phone may have kept.
const PER_PHONE: usize = 2000;
/// How many of one phone's may be under way at once.
const UNDER_WAY: usize = 8;

struct Entry<T> {
    /// What was asked, hashed: the same id must ask the same thing.
    asked: String,
    at: Instant,
    outcome: watch::Receiver<Option<T>>,
}

impl<T> Entry<T> {
    fn under_way(&self) -> bool {
        self.outcome.borrow().is_none() && self.outcome.has_changed().is_ok()
    }
}

/// Why something was not done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The id was used for something else.
    Reused,
    /// This phone has too much under way, or kept.
    TooBusy,
    /// Nobody knows what came of it.
    Unknown,
}

/// One phone's, by the ids it made.
type Kept<T> = HashMap<String, Entry<T>>;

pub struct Once<T> {
    phones: Mutex<HashMap<String, Kept<T>>>,
}

impl<T> Default for Once<T> {
    fn default() -> Self {
        Once { phones: Mutex::default() }
    }
}

/// Whether a request id has the form one must have.
pub fn is_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl<T: Clone + Send + Sync + 'static> Once<T> {
    /// Do `work`, unless `phone` has asked for `id` before: then wait for
    /// what came of it. Says whether it was a repeat. The work goes on if
    /// the caller is dropped, as it is when a phone's connection is.
    pub async fn run(
        &self,
        phone: &str,
        id: &str,
        asked: String,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Result<(T, bool), Refusal> {
        let (came_of_it, repeated) = self.run_within(phone, id, asked, work, Duration::MAX).await?;
        came_of_it.map(|came_of_it| (came_of_it, repeated)).ok_or(Refusal::Unknown)
    }

    /// [`Self::run`], waiting no longer than `wait`: `None` when the work is
    /// still going on then.
    pub async fn run_within(
        &self,
        phone: &str,
        id: &str,
        asked: String,
        work: impl Future<Output = T> + Send + 'static,
        wait: Duration,
    ) -> Result<(Option<T>, bool), Refusal> {
        let (mut outcome, repeated) = {
            let mut phones = self.phones.lock();
            let kept = phones.entry(phone.to_owned()).or_default();
            match kept.get(id) {
                Some(entry) if entry.asked != asked => return Err(Refusal::Reused),
                Some(entry) => (entry.outcome.clone(), true),
                None => {
                    kept.retain(|_, entry| entry.at.elapsed() < KEEP || entry.under_way());
                    if kept.len() >= PER_PHONE
                        || kept.values().filter(|entry| entry.under_way()).count() >= UNDER_WAY
                    {
                        return Err(Refusal::TooBusy);
                    }
                    let (done, outcome) = watch::channel(None);
                    tokio::spawn(async move {
                        let came_of_it = work.await;
                        let _ = done.send(Some(came_of_it));
                    });
                    let entry = Entry { asked, at: Instant::now(), outcome: outcome.clone() };
                    kept.insert(id.to_owned(), entry);
                    (outcome, false)
                }
            }
        };
        match tokio::time::timeout(wait, outcome.wait_for(Option::is_some)).await {
            Ok(Ok(came_of_it)) => Ok((came_of_it.clone(), repeated)),
            // The work panicked.
            Ok(Err(_)) => Err(Refusal::Unknown),
            Err(_) => Ok((None, repeated)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counted(count: &Arc<AtomicUsize>, takes: Duration) -> impl Future<Output = usize> + use<> {
        let count = count.clone();
        async move {
            tokio::time::sleep(takes).await;
            count.fetch_add(1, Ordering::SeqCst) + 1
        }
    }

    #[tokio::test]
    async fn the_same_request_is_done_once() {
        let once = Arc::new(Once::default());
        let count = Arc::new(AtomicUsize::new(0));
        let quick = Duration::from_millis(50);
        // At the same time, and again later.
        let (a, b) = tokio::join!(
            once.run("p", "request-1", "x".into(), counted(&count, quick)),
            once.run("p", "request-1", "x".into(), counted(&count, quick)),
        );
        assert_eq!((a, b), (Ok((1, false)), Ok((1, true))));
        let again = once.run("p", "request-1", "x".into(), counted(&count, quick)).await;
        assert_eq!(again, Ok((1, true)));
        // Something else under the same id; another phone's id is its own.
        let other = once.run("p", "request-1", "y".into(), counted(&count, quick)).await;
        assert_eq!(other, Err(Refusal::Reused));
        let theirs = once.run("q", "request-1", "y".into(), counted(&count, quick)).await;
        assert_eq!(theirs, Ok((2, false)));
        // Dropped by its caller, it is done all the same, once.
        let dropped = once.run("p", "request-2", "x".into(), counted(&count, quick));
        assert!(tokio::time::timeout(Duration::from_millis(5), dropped).await.is_err());
        let retried = once.run("p", "request-2", "x".into(), counted(&count, quick)).await;
        assert_eq!(retried, Ok((3, true)));
        // What takes longer than a caller waits is told of when asked again.
        let slow = Duration::from_millis(200);
        for (wait, told) in [(quick, None), (quick, None), (slow * 5, Some(4))] {
            let work = counted(&count, slow);
            let waited = once.run_within("p", "request-4", "x".into(), work, wait).await;
            assert_eq!(waited.unwrap().0, told);
        }
        // One that panics is never tried again.
        for _ in 0..2 {
            let broken = once.run("p", "request-3", "x".into(), async { panic!("expected") });
            assert_eq!(broken.await, Err(Refusal::Unknown));
        }
    }

    #[tokio::test]
    async fn one_phone_can_only_have_so_much_under_way() {
        let once: Arc<Once<()>> = Arc::new(Once::default());
        for n in 0..UNDER_WAY {
            let once = once.clone();
            tokio::spawn(async move {
                let slow = tokio::time::sleep(Duration::from_secs(5));
                let _ = once.run("p", &format!("request-{n}"), String::new(), slow).await;
            });
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let more = once.run("p", "request-x", String::new(), async {}).await;
        assert_eq!(more, Err(Refusal::TooBusy));
        assert_eq!(once.run("q", "request-x", String::new(), async {}).await, Ok(((), false)));
    }

    #[test]
    fn ids_have_a_form() {
        assert!(is_id("0b6f1d2e-8c4a-4f3b-9e7d-5a2c1b0e9f84"));
        for bad in ["", "short", "spaces are out", &"x".repeat(65), "new\nline-x"] {
            assert!(!is_id(bad), "{bad:?}");
        }
    }
}
