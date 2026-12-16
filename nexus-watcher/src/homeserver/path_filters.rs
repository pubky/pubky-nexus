//! Whether a homeserver reads every `path` filter of an `/events-stream` request.
//!
//! A homeserver older than 0.10 reads one filter of a request, the last, so asked for two
//! folders it sends the events of one. No homeserver says which it does. One that answers
//! `GET /info` with its features is 0.11 or later, and reads them all: that is the answer
//! kept here.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pubky_social_specs::PubkyId;
use tokio::time::Instant;
use tracing::{info, warn};

/// How long the answer that a homeserver does not read every filter is relied on, before
/// it is asked again: it may have been upgraded, or only failed to answer.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(300);

/// The last answer of a homeserver.
#[derive(Clone, Copy)]
struct Answer {
    reads_every_filter: bool,
    at: Instant,
}

/// What each homeserver last answered. A homeserver found to read every filter is not
/// asked again: none goes back to a version that does not.
#[derive(Default)]
pub(super) struct PathFilterSupport {
    homeservers: Mutex<HashMap<PubkyId, Arc<tokio::sync::Mutex<Option<Answer>>>>>,
}

impl PathFilterSupport {
    /// Whether `hs` reads every path filter of a request. It is asked with `ask` when it
    /// has not answered yet, or answered more than [`ASK_AGAIN_AFTER`] ago that it does not.
    ///
    /// The reads of one homeserver wait for one answer: the many users read at a start ask
    /// it once between them.
    pub(super) async fn reads_every_filter<F>(&self, hs: &PubkyId, ask: impl FnOnce() -> F) -> bool
    where
        F: Future<Output = bool>,
    {
        let homeserver = {
            let mut homeservers = self
                .homeservers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Arc::clone(homeservers.entry(hs.clone()).or_default())
        };
        // Held while the homeserver is asked.
        let mut answer = homeserver.lock().await;
        if let Some(last) = *answer {
            if last.reads_every_filter || last.at.elapsed() < ASK_AGAIN_AFTER {
                return last.reads_every_filter;
            }
        }

        let reads_every_filter = ask().await;
        let before = answer.map(|last| last.reads_every_filter);
        match (before, reads_every_filter) {
            (None, false) => warn!(
                homeserver = %hs,
                "Homeserver does not answer /info with its features, so it may read one path \
                 filter of a request: asking it for every event under /pub/",
            ),
            (Some(false), true) => info!(
                homeserver = %hs,
                "Homeserver answers /info with its features: asking it only for the folders read",
            ),
            _ => {}
        }
        *answer = Some(Answer {
            reads_every_filter,
            at: Instant::now(),
        });
        reads_every_filter
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const HS_ID: &str = "1hb71xx9km3f4pw5izsy1gn19ff1uuuqonw4mcygzobwkryujoiy";

    fn hs_id() -> PubkyId {
        PubkyId::try_from(HS_ID).expect("valid test Pubky ID")
    }

    fn other_hs_id() -> PubkyId {
        PubkyId::from(pubky::Keypair::random().public_key())
    }

    /// Asks `support` about `hs`, with a homeserver that answers `answer` and counts in
    /// `asked` each time it is asked.
    async fn ask(
        support: &PathFilterSupport,
        hs: &PubkyId,
        answer: bool,
        asked: &AtomicUsize,
    ) -> bool {
        support
            .reads_every_filter(hs, || async {
                asked.fetch_add(1, Ordering::SeqCst);
                answer
            })
            .await
    }

    /// A homeserver that reads every filter is asked once, however long ago.
    #[tokio::test(start_paused = true)]
    async fn a_homeserver_that_reads_every_filter_is_asked_once() {
        let (support, asked) = (PathFilterSupport::default(), AtomicUsize::new(0));

        assert!(ask(&support, &hs_id(), true, &asked).await);
        tokio::time::advance(ASK_AGAIN_AFTER * 10).await;
        // It would now answer that it does not: it is not asked.
        assert!(ask(&support, &hs_id(), false, &asked).await);

        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// A homeserver that does not is asked again only once [`ASK_AGAIN_AFTER`] has passed,
    /// and its new answer is the one kept.
    #[tokio::test(start_paused = true)]
    async fn a_homeserver_that_does_not_is_asked_again_after_a_while() {
        let (support, asked) = (PathFilterSupport::default(), AtomicUsize::new(0));

        assert!(!ask(&support, &hs_id(), false, &asked).await);
        tokio::time::advance(ASK_AGAIN_AFTER - Duration::from_millis(1)).await;
        // Upgraded since, but not asked yet.
        assert!(!ask(&support, &hs_id(), true, &asked).await);
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(ask(&support, &hs_id(), true, &asked).await);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// The wait before asking again starts at the last answer, not at the first.
    #[tokio::test(start_paused = true)]
    async fn the_wait_to_ask_again_starts_at_the_last_answer() {
        let (support, asked) = (PathFilterSupport::default(), AtomicUsize::new(0));

        ask(&support, &hs_id(), false, &asked).await;
        tokio::time::advance(ASK_AGAIN_AFTER).await;
        ask(&support, &hs_id(), false, &asked).await;
        assert_eq!(asked.load(Ordering::SeqCst), 2);

        tokio::time::advance(ASK_AGAIN_AFTER - Duration::from_millis(1)).await;
        ask(&support, &hs_id(), false, &asked).await;
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// One homeserver's answer says nothing of another.
    #[tokio::test(start_paused = true)]
    async fn each_homeserver_is_asked_for_itself() {
        let (support, asked) = (PathFilterSupport::default(), AtomicUsize::new(0));
        let other = other_hs_id();

        assert!(ask(&support, &hs_id(), true, &asked).await);
        assert!(!ask(&support, &other, false, &asked).await);

        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert!(ask(&support, &hs_id(), false, &asked).await);
        assert!(!ask(&support, &other, true, &asked).await);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// Reads of one homeserver that start together ask it once, and all get its answer.
    #[tokio::test(start_paused = true)]
    async fn reads_that_start_together_ask_a_homeserver_once() {
        let (support, asked) = (PathFilterSupport::default(), AtomicUsize::new(0));
        let hs = hs_id();
        let slow = || async {
            asked.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(1)).await;
            true
        };

        let answers =
            futures::future::join_all((0..20).map(|_| support.reads_every_filter(&hs, slow))).await;

        assert_eq!(answers, [true; 20]);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    /// A read that is dropped while it asks leaves the homeserver to be asked by the next.
    #[tokio::test(start_paused = true)]
    async fn a_read_dropped_while_asking_leaves_no_answer() {
        let (support, asked) = (PathFilterSupport::default(), AtomicUsize::new(0));
        let hs = hs_id();
        let never = || async {
            asked.fetch_add(1, Ordering::SeqCst);
            futures::future::pending::<bool>().await
        };

        let dropped = tokio::time::timeout(
            Duration::from_secs(1),
            support.reads_every_filter(&hs, never),
        );
        assert!(dropped.await.is_err());

        assert!(ask(&support, &hs, true, &asked).await);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// The change of a homeserver's answer is logged, and an answer that repeats is not.
    #[tokio::test(start_paused = true)]
    #[tracing_test::traced_test]
    async fn a_changed_answer_is_logged_once() {
        let (support, asked) = (PathFilterSupport::default(), AtomicUsize::new(0));

        ask(&support, &hs_id(), false, &asked).await;
        tokio::time::advance(ASK_AGAIN_AFTER).await;
        ask(&support, &hs_id(), false, &asked).await;
        logs_assert(|lines: &[&str]| {
            match lines
                .iter()
                .filter(|l| l.contains("every event under /pub/"))
                .count()
            {
                1 => Ok(()),
                n => Err(format!("logged {n} times")),
            }
        });
        assert!(!logs_contain("only for the folders read"));

        tokio::time::advance(ASK_AGAIN_AFTER).await;
        ask(&support, &hs_id(), true, &asked).await;
        assert!(logs_contain("only for the folders read"));
    }

    /// A homeserver that reads every filter from its first answer is not logged.
    #[tokio::test(start_paused = true)]
    #[tracing_test::traced_test]
    async fn a_homeserver_that_reads_every_filter_is_not_logged() {
        let (support, asked) = (PathFilterSupport::default(), AtomicUsize::new(0));

        ask(&support, &hs_id(), true, &asked).await;

        assert!(!logs_contain("Homeserver"));
    }
}
