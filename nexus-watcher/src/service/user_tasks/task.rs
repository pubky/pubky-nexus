use std::any::Any;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures::FutureExt;
use tokio::sync::{oneshot, watch};
use tracing::{debug, error, warn};

use super::schedule::PollSchedule;
use super::UserTaskKey;
use crate::errors::EventProcessorError;
use crate::service::indexer::ReadOutcome;

/// Spreads a wait, so users whose reads end together are not all read together again.
pub(super) type Jitter = fn(Duration) -> Duration;

/// Reads one user again and again, with `read`, until told to stop or the watcher shuts down.
/// `user` names them in what the task logs; no span lasts as long as the task does.
///
/// The first read comes after `first_wait`, and each later one after the wait `schedule`
/// gives for how the last one ended, spread by `jitter`. A failed read is logged and the user
/// is read again after the wait the schedule gives it: the task never ends on an error. A read that panics
/// counts as one that failed on the homeserver's side, so events that make a handler panic
/// are not handled again, up to the one that panics, more often than a failing homeserver is
/// asked. A read in progress is not interrupted, so the task ends after it.
pub(super) async fn run_user_task<R, Fut>(
    user: UserTaskKey,
    mut read: R,
    mut schedule: PollSchedule,
    first_wait: Duration,
    jitter: Jitter,
    mut stop_rx: oneshot::Receiver<()>,
    mut shutdown_rx: watch::Receiver<bool>,
) where
    R: FnMut() -> Fut,
    Fut: Future<Output = Result<ReadOutcome, EventProcessorError>>,
{
    let mut wait = first_wait;
    loop {
        // A shutdown signalled before this receiver was cloned is not a change to wait for.
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            // Polled top to bottom, so a signal that is already there wins over a wait that
            // has ended.
            biased;

            // A dropped sender counts as the signal too.
            _ = shutdown_rx.changed() => break,
            _ = &mut stop_rx => break,
            _ = tokio::time::sleep(wait) => {}
        }

        let result = AssertUnwindSafe(read())
            .catch_unwind()
            .await
            .unwrap_or_else(|panic| {
                let panic = panic_text(panic.as_ref());
                error!(
                    user_id = %user.user_id, homeserver = %user.hs_id, panic,
                    "Reading the user's events panicked",
                );
                Err(EventProcessorError::internal_error(format!(
                    "the read panicked: {panic}"
                )))
            });
        wait = jitter(schedule.wait_after(&result));
        if let Err(error) = result {
            warn!(
                user_id = %user.user_id, homeserver = %user.hs_id, %error,
                retry_in_secs = wait.as_secs(),
                "Reading the user's events failed; reading them again later",
            );
        }
    }
    debug!(user_id = %user.user_id, homeserver = %user.hs_id, "User task ended");
}

/// What a panic said: the message of a `panic!`, which is all a read's own code and its
/// dependencies raise.
fn panic_text(panic: &(dyn Any + Send)) -> &str {
    if let Some(text) = panic.downcast_ref::<&str>() {
        text
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text
    } else {
        "a panic that carried no message"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::user_tasks::schedule::PollTiming;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use tokio::task::JoinHandle;
    use tokio::time::Instant;
    use tracing::Instrument;

    type ReadResult = Result<ReadOutcome, EventProcessorError>;

    fn timing() -> PollTiming {
        PollTiming {
            poll_interval: Duration::from_secs(5),
            idle_poll_interval: Duration::from_secs(300),
            initial_backoff: Duration::from_secs(60),
            max_backoff: Duration::from_secs(3_600),
        }
    }

    fn no_jitter(wait: Duration) -> Duration {
        wait
    }

    fn user() -> UserTaskKey {
        UserTaskKey {
            user_id: "the-user".into(),
            hs_id: "the-homeserver".into(),
        }
    }

    /// A task whose reads answer `results` in order, then find nothing, and record how many
    /// seconds after the task started each one ran.
    struct Task {
        handle: JoinHandle<()>,
        reads: Arc<Mutex<Vec<u64>>>,
        stop_tx: Option<oneshot::Sender<()>>,
        shutdown_tx: watch::Sender<bool>,
    }

    impl Task {
        fn spawn(results: Vec<ReadResult>, first_wait: Duration, jitter: Jitter) -> Self {
            Self::spawn_with_shutdown(results, first_wait, jitter, watch::channel(false))
        }

        fn spawn_with_shutdown(
            results: Vec<ReadResult>,
            first_wait: Duration,
            jitter: Jitter,
            (shutdown_tx, shutdown_rx): (watch::Sender<bool>, watch::Receiver<bool>),
        ) -> Self {
            let reads = Arc::new(Mutex::new(Vec::new()));
            let (stop_tx, stop_rx) = oneshot::channel();
            let started = Instant::now();
            let mut results = VecDeque::from(results);
            let recorded = reads.clone();
            let read = move || {
                recorded.lock().unwrap().push(started.elapsed().as_secs());
                let result = results.pop_front().unwrap_or(Ok(ReadOutcome::Idle));
                async move { result }
            };
            let handle = tokio::spawn(run_user_task(
                user(),
                read,
                PollSchedule::new(timing()),
                first_wait,
                jitter,
                stop_rx,
                shutdown_rx,
            ));
            Self {
                handle,
                reads,
                stop_tx: Some(stop_tx),
                shutdown_tx,
            }
        }

        /// Tells the task to stop.
        fn stop(&mut self) {
            let stop_tx = self.stop_tx.take().expect("not stopped yet");
            stop_tx.send(()).expect("the task is running");
        }

        /// When the reads so far ran, in seconds after the task started.
        fn reads(&self) -> Vec<u64> {
            self.reads.lock().unwrap().clone()
        }
    }

    /// Lets the task run until `secs` after the test started. Time is paused, so it only
    /// moves through the task's own waits and this one.
    async fn run_until(secs: u64, started: Instant) {
        tokio::time::sleep_until(started + Duration::from_secs(secs)).await;
        // The task woken at the same instant runs before the test goes on.
        tokio::task::yield_now().await;
    }

    /// The task reads when the schedule says: at once after a full read, after the poll
    /// interval after events, less and less often with none, and after a backoff once a read
    /// fails, without ending.
    #[tokio::test(start_paused = true)]
    async fn reads_follow_the_schedule() {
        let started = Instant::now();
        let task = Task::spawn(
            vec![
                Ok(ReadOutcome::More),
                Ok(ReadOutcome::CaughtUp),
                Ok(ReadOutcome::Idle),
                Ok(ReadOutcome::Idle),
                Err(EventProcessorError::HsEventsStreamServerError("503".into())),
                Ok(ReadOutcome::Idle),
            ],
            Duration::from_secs(3),
            no_jitter,
        );

        run_until(200, started).await;

        // 3: first wait. 3: at once after More. 8: +5 after CaughtUp. 13, 23: idle waits of
        // 5 then 10. 83: +60 after the failure. 103: the idle wait goes on from 20.
        assert_eq!(task.reads(), [3, 3, 8, 13, 23, 83, 103, 143]);
        assert!(!task.handle.is_finished(), "a failed read ended the task");
    }

    /// A read that panics does not end the task: the user is read again after the backoff of
    /// a read the homeserver failed. What the panic said is logged with the user it was for,
    /// since the panic hook names none.
    #[tokio::test(start_paused = true)]
    #[tracing_test::traced_test]
    async fn a_read_that_panics_is_a_failed_read() {
        let started = Instant::now();
        let reads = Arc::new(Mutex::new(Vec::new()));
        let recorded = reads.clone();
        let read = move || {
            let mut reads = recorded.lock().unwrap();
            reads.push(started.elapsed().as_secs());
            let first = reads.len() == 1;
            async move {
                if first {
                    panic!("the first read panics");
                }
                Ok(ReadOutcome::Idle)
            }
        };
        let (_stop_tx, stop_rx) = oneshot::channel();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = run_user_task(
            user(),
            read,
            PollSchedule::new(timing()),
            Duration::from_secs(3),
            no_jitter,
            stop_rx,
            shutdown_rx,
        );
        // In the test's span, which is where `logs_assert` looks
        let handle = tokio::spawn(task.in_current_span());

        run_until(70, started).await;

        // 3: first wait. 63: +60, the initial backoff. 68: the idle wait of 5.
        assert_eq!(*reads.lock().unwrap(), [3, 63, 68]);
        assert!(!handle.is_finished(), "a read that panicked ended the task");
        logs_assert(|lines| {
            let logged = |level: &str, texts: &[&str]| {
                lines.iter().any(|line| {
                    line.contains(level)
                        && line.contains("user_id=the-user")
                        && line.contains("homeserver=the-homeserver")
                        && texts.iter().all(|text| line.contains(text))
                })
            };
            let panic_logged = logged(" ERROR ", &["panic=\"the first read panics\""]);
            let failure_logged = logged(
                " WARN ",
                &[
                    "the read panicked: the first read panics",
                    "retry_in_secs=60",
                ],
            );
            match (panic_logged, failure_logged) {
                (true, true) => Ok(()),
                _ => Err(format!(
                    "panic logged: {panic_logged}, failed read logged: {failure_logged}"
                )),
            }
        });
    }

    /// Every wait the schedule gives goes through the jitter.
    #[tokio::test(start_paused = true)]
    async fn waits_are_jittered() {
        fn twice(wait: Duration) -> Duration {
            wait * 2
        }
        let started = Instant::now();
        let task = Task::spawn(vec![Ok(ReadOutcome::CaughtUp)], Duration::ZERO, twice);

        run_until(25, started).await;

        // 0: first wait. 10: 5 doubled after CaughtUp. 20: the idle wait of 5 doubled.
        assert_eq!(task.reads(), [0, 10, 20]);
    }

    /// A stopped task reads no more, and ends without waiting out its wait.
    #[tokio::test(start_paused = true)]
    async fn stop_ends_the_task() {
        let started = Instant::now();
        let mut task = Task::spawn(vec![], Duration::from_secs(3), no_jitter);
        run_until(4, started).await;

        task.stop();
        run_until(5, started).await;

        assert!(
            task.handle.is_finished(),
            "the task did not end when stopped"
        );
        assert_eq!(task.reads(), [3]);
    }

    /// A task whose stop sender is dropped has nothing left to stop it, so it ends.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_stop_sender_ends_the_task() {
        let started = Instant::now();
        let mut task = Task::spawn(vec![], Duration::from_secs(3), no_jitter);

        drop(task.stop_tx.take());
        run_until(1, started).await;

        assert!(task.handle.is_finished());
        assert!(task.reads().is_empty());
    }

    /// The shutdown signal ends the task during a wait.
    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_task() {
        let started = Instant::now();
        let task = Task::spawn(vec![], Duration::from_secs(3), no_jitter);
        run_until(4, started).await;

        task.shutdown_tx.send(true).unwrap();
        run_until(5, started).await;

        assert!(
            task.handle.is_finished(),
            "the task did not end at shutdown"
        );
        assert_eq!(task.reads(), [3]);
    }

    /// A task started after the shutdown signal does not read, even with no wait before its
    /// first read.
    #[tokio::test(start_paused = true)]
    async fn a_task_started_after_shutdown_does_not_read() {
        let started = Instant::now();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        shutdown_tx.send(true).unwrap();
        // A receiver cloned after the signal has seen it, as a task's receiver has.
        let shutdown = (shutdown_tx, shutdown_rx.clone());
        let task = Task::spawn_with_shutdown(vec![], Duration::ZERO, no_jitter, shutdown);

        run_until(1, started).await;

        assert!(task.handle.is_finished());
        assert!(task.reads().is_empty());
    }

    /// A stop signalled while a wait ends is honoured before the read the wait led to.
    #[tokio::test(start_paused = true)]
    async fn a_stop_wins_over_a_wait_that_has_ended() {
        let mut task = Task::spawn(vec![], Duration::ZERO, no_jitter);

        // Sent before the task is first polled: its wait of zero has ended too.
        task.stop();
        (&mut task.handle).await.unwrap();

        assert!(task.reads().is_empty());
    }
}
