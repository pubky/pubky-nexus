//! The [`Run`]: one pass over one Homeserver, in which Events are read from a Cursor and each
//! is handed to the Handler, on its own task ([`run_on_own_task`]), with opt-in Retry through
//! [`dispatch_retryable_error`].
//!
//! Implement it when the Consumers ([`Watcher`](crate::Watcher)) are not enough: your own
//! Cursor store, your own Event, Retry, or many Homeservers under a
//! [`Cycle`](crate::cycle::Cycle). Implement [`FromEventLine`] when your Run reads the Event
//! lines of an Events feed into your own Event.
//!
//! What else your own Run names is in the modules next to this one: the Protocol checks it
//! applies to a Homeserver's answer in [`protocol`](crate::protocol), the Retry hooks in
//! [`retry`](crate::retry), and the Cycle in [`cycle`](crate::cycle).

use std::fmt::{Debug, Display};
use std::{future::Future, sync::Arc, time::Duration};

use pubky::PublicKey;
use tracing::{error, trace, warn, Instrument};

use crate::client::{format_error_body, MAX_ERROR_BODY};
#[cfg(doc)]
use crate::retry::dispatch_retryable_error;

/// How long a Run may take before it is logged as slow, unless it sets its own
/// ([`Run::slow_run_threshold`]).
pub const SLOW_RUN_THRESHOLD: Duration = Duration::from_secs(3_600);

/// How a Run ended when it did not fail.
/// Returned by [`Run::run_internal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// The Run ended without failing or reaching its Budget: it did the work it found, or
    /// stopped early for shutdown.
    /// [`Run::run`] then returns `Ok`.
    Completed,
    /// The Run reached its Budget and ended with work left, keeping the Cursors it reached.
    /// It has not failed: no Event failed, and nothing goes to a Retry.
    /// [`Run::run`] then returns [`RunError::BudgetSpent`].
    BudgetSpent,
}

/// Why a Run did not complete.
/// Returned by [`Run::run`] and [`run_on_own_task`].
#[derive(Debug, thiserror::Error)]
pub enum RunError<Err> {
    /// [`Run::run_internal`] failed with the Run's own error.
    #[error("Internal error: {0}")]
    Internal(Err),
    /// The Run's task panicked, or its runtime shut down while the caller still waited: see
    /// [`run_on_own_task`].
    #[error("Execution panicked")]
    Panicked,
    /// The Run reached its Budget: see [`RunOutcome::BudgetSpent`].
    #[error("Run budget spent")]
    BudgetSpent,
}

/// `text`, cut to its first 4 KiB: what a log line holds of a Homeserver's Event line.
fn capped(text: impl Display) -> String {
    format_error_body(text.to_string().as_bytes(), MAX_ERROR_BODY)
}

impl<Err> RunError<Err> {
    /// Whether the Run panicked ([`RunError::Panicked`]).
    pub fn is_panic(&self) -> bool {
        matches!(self, RunError::Panicked)
    }
}

/// How one Event line parsed.
/// Returned by [`FromEventLine::from_event_line`].
#[derive(Debug)]
#[non_exhaustive]
pub enum EventLineOutcome<E> {
    /// A line the Indexer handles.
    /// Handed to [`Run::handle_event`].
    Parsed(E),
    /// A well-formed line the Indexer ignores.
    /// Dropped silently by [`Run::handle_event_line`].
    Skipped,
    /// A line naming a Resource the Indexer does not recognise.
    /// Logged and skipped by [`Run::handle_event_line`].
    Unrecognized {
        /// Why the Resource was not recognised, logged by [`Run::handle_event_line`].
        reason: String,
    },
}

/// Parses an Event line (`PUT <uri>` / `DEL <uri>`) into the Indexer's own Event. A line that
/// cannot be parsed at all is an error; the Run logs it and moves on, since Event lines come
/// from untrusted Homeservers.
/// [`FeedEvent`](crate::FeedEvent) implements it.
pub trait FromEventLine: Sized {
    /// Why a line could not be parsed at all. Logged by [`Run::handle_event_line`], never
    /// returned to the caller.
    type Error: std::fmt::Display;

    /// Parses `line`, one of a Batch's [`FeedBatch::event_lines`](crate::protocol::FeedBatch).
    fn from_event_line(line: &str) -> Result<EventLineOutcome<Self>, Self::Error>;
}

/// A Run: one pass over one Homeserver, in which Events are read from a Cursor and each is
/// handed to the Handler. It can be stopped gracefully through a shutdown signal the
/// implementation watches.
///
/// An implementation is one Run: a Consumer makes one per call, and a
/// [`Cycle`](crate::cycle::Cycle) builds one per Turn and uses it once. Generic over its Event
/// `E` and error type `Err`.
#[async_trait::async_trait]
pub trait Run<E, Err>: Send + Sync + 'static
where
    E: Send + Sync + 'static,
    Err: Display + Debug + Send + Sync + 'static,
{
    /// A short service label (e.g. `FeedConsumer`), named in the span and logs of
    /// [`Self::run`].
    fn instance_name(&self) -> &'static str;

    /// The Homeserver pubkey this Run reads Events from, named in the span and logs of
    /// [`Self::run`].
    fn hs_pubkey(&self) -> &PublicKey;

    /// Runs [`Self::run_internal`] on its own task, and waits for it to end: see
    /// [`run_on_own_task`].
    ///
    /// # Panics
    ///
    /// Outside a Tokio runtime with its time driver: see
    /// [`run_on_own_task`](crate::run::run_on_own_task#panics).
    async fn run(self: Arc<Self>) -> Result<(), RunError<Err>> {
        let slow_run_threshold = self.slow_run_threshold().unwrap_or(SLOW_RUN_THRESHOLD);
        let instance_name = self.instance_name();
        let hs_pubkey = self.hs_pubkey().clone();
        run_on_own_task(
            instance_name,
            Some(&hs_pubkey),
            slow_run_threshold,
            self.run_internal(),
        )
        .await
    }

    /// The pass itself; [`Self::run`] calls it on its own task.
    ///
    /// Returns how the Run ended ([`RunOutcome`]), or the error it failed with.
    async fn run_internal(self: Arc<Self>) -> Result<RunOutcome, Err>;

    /// How long this Run may take before it is logged as slow.
    ///
    /// If not set, the [`SLOW_RUN_THRESHOLD`] is applied.
    fn slow_run_threshold(&self) -> Option<Duration> {
        None
    }

    /// Hands `event` to the Indexer's Handler, from [`Self::handle_event`] once
    /// [`Self::should_handle_event`] accepted it.
    async fn handle(&self, event: &E) -> Result<(), Err>;

    /// Parses one Event line and hands its Event to [`Self::handle_event`]. A line that does
    /// not parse, or names a Resource the Indexer does not recognise, is logged and
    /// skipped: Event lines come from untrusted Homeservers. What is logged of it is cut to
    /// its first 4 KiB.
    async fn handle_event_line(&self, line: &str) -> Result<(), Err>
    where
        E: FromEventLine + Debug,
    {
        let outcome = match E::from_event_line(line) {
            Ok(outcome) => outcome,
            // Invalid Event lines come from untrusted Homeservers; treat as bad peer data, not
            // the Indexer's errors.
            Err(e) => {
                warn!(error = %capped(e), "Invalid event line");
                return Ok(());
            }
        };
        match outcome {
            EventLineOutcome::Skipped => {}
            EventLineOutcome::Unrecognized { reason } => {
                warn!(reason = %capped(reason), "Unrecognized event URI");
            }
            EventLineOutcome::Parsed(event) => {
                trace!(?event, "Processing event");
                self.handle_event(&event).await?;
            }
        }

        Ok(())
    }

    /// Handles the failure of handling `event`.
    ///
    /// Called by [`Self::handle_event`]. Returns:
    /// - `Ok(())` to go on with the Batch
    /// - `Err(e)` to fail [`Self::handle_event`] with it, which stops a Run that passes it on
    ///
    /// The default fails fast. A Run that hands failed Events back for a Retry overrides it
    /// and calls [`dispatch_retryable_error`].
    async fn handle_error(&self, _event: &E, error: Err) -> Result<(), Err> {
        Err(error)
    }

    /// Decides whether this Run hands `event` to the Handler.
    ///
    /// Called at the start of [`Self::handle_event`], before the Event is handed to
    /// [`Self::handle`]. The default always handles the Event.
    async fn should_handle_event(&self, _event: &E) -> Result<bool, Err> {
        Ok(true)
    }

    /// The span [`Self::handle_event`] runs in. It must declare the empty fields
    /// `otel.status_code` and `otel.status_message`, which record the Event's outcome.
    fn event_span(&self, _event: &E) -> tracing::Span {
        tracing::info_span!(
            "event.process",
            otel.status_code = tracing::field::Empty,
            otel.status_message = tracing::field::Empty,
        )
    }

    /// Handles `event` in its span, and hands a failure to [`Self::handle_error`].
    async fn handle_event(&self, event: &E) -> Result<(), Err> {
        // Not `Span::current()`: with this span disabled, that is the span around it
        let span = self.event_span(event);
        async {
            match self.should_handle_event(event).await {
                Ok(true) => {}
                Ok(false) => {
                    span.record("otel.status_code", "UNSET");
                    span.record("otel.status_message", "SKIPPED");
                    return Ok(());
                }
                Err(e) => {
                    span.record("otel.status_code", "ERROR");
                    span.record("otel.status_message", tracing::field::display(&e));
                    return self.handle_error(event, e).await;
                }
            }

            if let Err(e) = self.handle(event).await {
                span.record("otel.status_code", "ERROR");
                span.record("otel.status_message", tracing::field::display(&e));

                self.handle_error(event, e).await?;
            } else {
                span.record("otel.status_code", "OK");
            }

            Ok(())
        }
        .instrument(span.clone())
        .await
    }
}

/// Runs `run_internal`, the Run labelled `instance_name`, on its own task, and waits for it
/// to end.
///
/// A Run that takes longer than `slow_run_threshold` is logged as slow, again after each
/// further threshold, and still waited for: it is not stopped, so the next Run cannot start
/// next to it. A Run that never returns therefore holds up its caller for good.
///
/// `hs_pubkey` is the Homeserver pubkey the Run is bound to, named in its span as bare
/// z-base-32 text. A Run that is not bound to one Homeserver names none.
///
/// # Panics
///
/// Outside a Tokio runtime, or on one built without its time driver (`enable_time`): the Run
/// is spawned as a task and waited for under a timer.
///
/// # Cancel safety
///
/// Dropping the returned future, as a `timeout` or a `select!` does, aborts the Run's task
/// without waiting for it to end. The Run returns nothing, so its Checkpoints are lost,
/// unless it stored them itself: the next Run starts from the Cursors in the Indexer's
/// Cursor store. To end a Run and keep its Checkpoints, use the shutdown signal the Run
/// watches.
///
/// The task stops at its next await that is not ready at once. Until then, a Handler that
/// never waits may still be handed Events while a Run started right after hands it the same
/// ones. A Handler call may be cancelled between two awaits
/// ([`EventHandler::handle`](crate::EventHandler::handle)).
pub async fn run_on_own_task<Err>(
    instance_name: &'static str,
    hs_pubkey: Option<&PublicKey>,
    slow_run_threshold: Duration,
    run_internal: impl Future<Output = Result<RunOutcome, Err>> + Send + 'static,
) -> Result<(), RunError<Err>>
where
    Err: Display + Debug + Send + 'static,
{
    match wait_on_own_task(instance_name, hs_pubkey, slow_run_threshold, run_internal).await {
        Ok(Ok(RunOutcome::Completed)) => Ok(()),
        Ok(Ok(RunOutcome::BudgetSpent)) => Err(RunError::BudgetSpent),
        Ok(Err(e)) => Err(RunError::Internal(e)),
        Err(Panicked) => Err(RunError::Panicked),
    }
}

/// The task of a Run ended without returning: it panicked.
pub(crate) struct Panicked;

/// Runs `run` on its own task as [`run_on_own_task`] does, and returns what it returned, or
/// [`Panicked`]. A Run that fails is logged. Dropping this future aborts the task, as
/// [`run_on_own_task`] says under "Cancel safety".
pub(crate) async fn wait_on_own_task<T, Err>(
    instance_name: &'static str,
    hs_pubkey: Option<&PublicKey>,
    slow_run_threshold: Duration,
    run: impl Future<Output = Result<T, Err>> + Send + 'static,
) -> Result<Result<T, Err>, Panicked>
where
    T: Send + 'static,
    Err: Debug + Send + 'static,
{
    let homeserver = hs_pubkey.map(|hs_pubkey| tracing::field::display(hs_pubkey.as_inner()));
    let span = tracing::info_span!(
        "watcher.run",
        service = %instance_name,
        homeserver,
    );
    let started = tokio::time::Instant::now();
    let mut handle = tokio::spawn(run.instrument(span));
    // Left running, the task would read from the same Cursors as the caller's next Run.
    let _abort_on_drop = AbortOnDrop(handle.abort_handle());

    let join_result = loop {
        match tokio::time::timeout(slow_run_threshold, &mut handle).await {
            Ok(join_result) => break join_result,
            Err(_) => warn!(
                service = %instance_name,
                homeserver,
                running_for_secs = started.elapsed().as_secs(),
                "Run is slow; waiting for it to end"
            ),
        }
    };

    // Every `JoinError` counts as a panic: `AbortOnDrop` cancels the task only once nobody
    // waits here, so the only other cause is the runtime shutting down.
    let result = join_result
        .inspect_err(|je| {
            error!(
                service = %instance_name,
                homeserver,
                error = ?je,
                "Run's task could not be joined"
            )
        })
        .map_err(|_| Panicked)?;

    if let Err(e) = &result {
        error!(
            service = %instance_name,
            homeserver,
            error = ?e,
            "Run failed"
        );
    }
    Ok(result)
}

/// Aborts the task of a Run when the future waiting for it is dropped.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use pubky::{Keypair, PublicKey};
    use tokio::sync::oneshot;

    use super::{run_on_own_task, EventLineOutcome, FromEventLine, Run, RunError, RunOutcome};

    /// A caller that wraps a Run in a `timeout` drops its future: the Run's task is aborted
    /// with it, not left running next to the caller's next Run.
    #[tokio::test(start_paused = true)]
    async fn dropping_the_future_of_a_run_aborts_its_task() {
        let (alive_tx, alive_rx) = oneshot::channel::<()>();

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            run_on_own_task::<Infallible>("NeverEnds", None, Duration::from_secs(60), async {
                // Held by the Run's task until the task ends: dropped only when it is aborted.
                let _alive = alive_tx;
                std::future::pending::<()>().await;
                Ok(RunOutcome::Completed)
            }),
        )
        .await;

        assert!(result.is_err(), "the run never ends, so the timeout fires");
        tokio::time::timeout(Duration::from_secs(3_600), alive_rx)
            .await
            .expect("the run's task is still running after its future was dropped")
            .expect_err("the task cannot send, only drop its sender");
    }

    /// A Run that takes longer than its slow-run threshold is still waited for, not stopped.
    #[tokio::test(start_paused = true)]
    async fn a_slow_run_is_still_waited_for() {
        let hs_pubkey = Keypair::random().public_key();
        let result = run_on_own_task::<Infallible>(
            "SlowRun",
            Some(&hs_pubkey),
            Duration::from_secs(60),
            async {
                tokio::time::sleep(Duration::from_secs(250)).await;
                Ok(RunOutcome::Completed)
            },
        )
        .await;

        assert!(result.is_ok(), "the run is waited for, not stopped");
    }

    /// The Event of the test's own Runs: an Event line as it is. The lines `skipped`,
    /// `unrecognized` and `invalid` parse as their names say.
    #[derive(Debug)]
    struct Line(String);

    impl FromEventLine for Line {
        type Error = &'static str;

        fn from_event_line(line: &str) -> Result<EventLineOutcome<Self>, Self::Error> {
            match line {
                "skipped" => Ok(EventLineOutcome::Skipped),
                "unrecognized" => Ok(EventLineOutcome::Unrecognized {
                    reason: "no such resource".into(),
                }),
                "invalid" => Err("not an event line"),
                line => Ok(EventLineOutcome::Parsed(Line(line.into()))),
            }
        }
    }

    /// An Indexer's own Run that keeps the trait's defaults but `should_handle_event`: it
    /// does not handle the Event `refused`, and cannot decide on `unchecked`. Its Handler
    /// records the Events it gets, and fails on `fails`. Its pass ends as `ends` says.
    struct OwnRun {
        hs_pubkey: PublicKey,
        handled: Mutex<Vec<String>>,
        ends: fn() -> Result<RunOutcome, &'static str>,
    }

    fn own_run(ends: fn() -> Result<RunOutcome, &'static str>) -> Arc<OwnRun> {
        Arc::new(OwnRun {
            hs_pubkey: Keypair::random().public_key(),
            handled: Mutex::default(),
            ends,
        })
    }

    #[async_trait::async_trait]
    impl Run<Line, &'static str> for OwnRun {
        fn instance_name(&self) -> &'static str {
            "OwnRun"
        }

        fn hs_pubkey(&self) -> &PublicKey {
            &self.hs_pubkey
        }

        async fn run_internal(self: Arc<Self>) -> Result<RunOutcome, &'static str> {
            (self.ends)()
        }

        async fn handle(&self, event: &Line) -> Result<(), &'static str> {
            if event.0 == "fails" {
                return Err("the handler failed");
            }
            self.handled.lock().unwrap().push(event.0.clone());
            Ok(())
        }

        async fn should_handle_event(&self, event: &Line) -> Result<bool, &'static str> {
            match event.0.as_str() {
                "refused" => Ok(false),
                "unchecked" => Err("the check failed"),
                _ => Ok(true),
            }
        }
    }

    /// `Run::run` reports how the pass ended: `Ok` when it completed, and why when it spent
    /// its Budget, failed with its own error, or panicked.
    #[tokio::test]
    async fn a_run_reports_how_its_pass_ended() {
        let completed = own_run(|| Ok(RunOutcome::Completed)).run().await;
        assert!(matches!(completed, Ok(())), "{completed:?}");

        let budget_spent = own_run(|| Ok(RunOutcome::BudgetSpent)).run().await;
        assert!(
            matches!(budget_spent, Err(RunError::BudgetSpent)),
            "{budget_spent:?}"
        );

        let failed = own_run(|| Err("the run failed")).run().await;
        assert!(
            matches!(failed, Err(RunError::Internal("the run failed"))),
            "{failed:?}"
        );

        let panicked = own_run(|| panic!("the run panicked")).run().await;
        assert!(matches!(panicked, Err(RunError::Panicked)), "{panicked:?}");
    }

    /// Of a Batch's Event lines, only an Event the Run accepts reaches the Handler. A line
    /// that is skipped, unrecognized or invalid, and an Event `should_handle_event` refuses,
    /// do not, and none of them fails the Run.
    #[tokio::test]
    async fn only_an_event_the_run_accepts_reaches_the_handler() {
        let run = own_run(|| Ok(RunOutcome::Completed));

        for line in [
            "first",
            "skipped",
            "unrecognized",
            "invalid",
            "refused",
            "second",
        ] {
            assert_eq!(run.handle_event_line(line).await, Ok(()), "{line}");
        }

        assert_eq!(*run.handled.lock().unwrap(), ["first", "second"]);
    }

    /// By default a Run fails fast: the error of its Handler, or of `should_handle_event`,
    /// is returned for the Run to stop on.
    #[tokio::test]
    async fn a_failed_event_fails_fast_by_default() {
        let run = own_run(|| Ok(RunOutcome::Completed));

        for (line, error) in [
            ("fails", "the handler failed"),
            ("unchecked", "the check failed"),
        ] {
            assert_eq!(run.handle_event_line(line).await, Err(error), "{line}");
        }

        assert!(run.handled.lock().unwrap().is_empty());
    }

    /// A Run that overrides `handle_error` to set a failed Event aside and go on, as one
    /// with a Retry queue does. Its Handler fails on every Event.
    struct SetsFailuresAside {
        hs_pubkey: PublicKey,
        set_aside: Mutex<Vec<(String, &'static str)>>,
    }

    #[async_trait::async_trait]
    impl Run<Line, &'static str> for SetsFailuresAside {
        fn instance_name(&self) -> &'static str {
            "SetsFailuresAside"
        }

        fn hs_pubkey(&self) -> &PublicKey {
            &self.hs_pubkey
        }

        async fn run_internal(self: Arc<Self>) -> Result<RunOutcome, &'static str> {
            Ok(RunOutcome::Completed)
        }

        async fn handle(&self, _event: &Line) -> Result<(), &'static str> {
            Err("the handler failed")
        }

        async fn handle_error(
            &self,
            event: &Line,
            error: &'static str,
        ) -> Result<(), &'static str> {
            let failure = (event.0.clone(), error);
            self.set_aside.lock().unwrap().push(failure);
            Ok(())
        }
    }

    /// A Run whose `handle_error` answers `Ok` goes on with its Batch: each failed Event is
    /// given to it with the Handler's error, and none fails the Run.
    #[tokio::test]
    async fn a_run_whose_handle_error_answers_ok_goes_on_with_its_batch() {
        let run = SetsFailuresAside {
            hs_pubkey: Keypair::random().public_key(),
            set_aside: Mutex::default(),
        };

        for line in ["first", "second"] {
            assert_eq!(run.handle_event_line(line).await, Ok(()), "{line}");
        }

        assert_eq!(
            *run.set_aside.lock().unwrap(),
            [
                ("first".to_string(), "the handler failed"),
                ("second".to_string(), "the handler failed"),
            ]
        );
    }
}
