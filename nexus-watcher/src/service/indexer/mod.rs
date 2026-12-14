mod hs_mapping;
mod user;

pub(crate) use hs_mapping::HsMapping;
pub use user::{ReadOutcome, UserEventProcessor, RATE_LIMITED_FETCH_ATTEMPTS};

use std::{fmt::Display, future::Future, sync::Arc, time::Duration};

use crate::errors::EventProcessorError;
use crate::events::retry::RetryScheduler;
use crate::events::Event;
use crate::events::EventHandler;
use pubky_social_specs::PubkyId;
use tracing::{debug, error, warn, Instrument};

/// Possible error types of an event processor run
#[derive(Debug)]
pub enum RunError {
    Internal(EventProcessorError),
    Panicked,
}

impl std::error::Error for RunError {}

impl Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Internal(err) => write!(f, "Internal error: {err}"),
            RunError::Panicked => write!(f, "Execution panicked"),
        }
    }
}

/// What a reader of a homeserver's events does with each event: hand it to the event handler,
/// and stop on, drop or queue a failure.
#[async_trait::async_trait]
pub trait TEventProcessor: Send + Sync + 'static {
    /// Returns the event handler used to process events.
    ///
    /// This allows for flexible event handling implementations, including mocked versions for testing.
    fn event_handler(&self) -> &Arc<dyn EventHandler>;

    /// Returns the retry scheduler used by [`Self::handle_error`] to enqueue failed
    /// events for later retry. Returns `None` for a processor that queues no retries, as the
    /// test mocks do: [`Self::handle_error`] then drops a retryable failure.
    fn retry_scheduler(&self) -> Option<&Arc<RetryScheduler>> {
        None
    }

    /// The homeserver this processor reads events from. Every event line it stores starts with
    /// this key ([`EventLine`](nexus_common::models::event::EventLine)), and every retry entry
    /// it queues carries it as the origin homeserver.
    fn homeserver_id(&self) -> &PubkyId;

    /// Handles an error of event processing from event processing (e.g. logging, scheduling retries).
    ///
    /// Called in the event processing loop. By default [`Self::stop_or_queue`] decides; a
    /// processor that stops its batch on more errors overrides this.
    ///
    /// Returns:
    /// - `Ok(())` - Continue processing the batch (errors not worth retrying are dropped, the
    ///   rest are queued for retry)
    /// - `Err(e)` - Stop processing and return error (for errors that should not be retried right now)
    async fn handle_error(
        &self,
        event: &Event,
        error: EventProcessorError,
    ) -> Result<(), EventProcessorError> {
        self.stop_or_queue(event, error).await
    }

    /// Stops the batch on an error that should not be retried right now, drops one not worth
    /// retrying, and queues the rest for retry.
    async fn stop_or_queue(
        &self,
        event: &Event,
        error: EventProcessorError,
    ) -> Result<(), EventProcessorError> {
        if error.should_not_retry_now() {
            warn!(error = %error, "Got should-not-retry-now error, stopping batch");
            return Err(error);
        }

        if !RetryScheduler::should_enqueue_related_event(&error) {
            // No flip is dropped here: its step runs before the fetch and every failure of it
            // is queued, so a `social/v1` profile PUT that is 404 or invalid is a `v1` user's
            // own edit.
            debug!(
                event.uri = %event.uri,
                error = %error,
                "Error not worth retrying, skipping event"
            );
            return Ok(());
        }

        let Some(scheduler) = self.retry_scheduler() else {
            return Ok(());
        };

        let homeserver_id = self.homeserver_id();
        if error.is_missing_dependency() {
            scheduler.queue_missing_dep(event, homeserver_id).await
        } else {
            warn!(error = %error, "Transient error, queuing event for retry");
            scheduler.queue_transient(event, homeserver_id).await
        }
    }

    /// Processes an event and delegates to [`Self::handle_error`] on failure.
    #[tracing::instrument(
        name = "event.process",
        skip_all,
        fields(
            event.resource = %event.target.resource_name(),
            event.uri = %event.uri,
            event.r#type = %event.event_type,
            event.user_id = %event.target.user_id(),
            event.resource_id = event.target.resource_id(),
            otel.status_code = tracing::field::Empty,
            otel.status_message = tracing::field::Empty,
        )
    )]
    async fn handle_event(&self, event: &Event) -> Result<(), EventProcessorError> {
        let span = tracing::Span::current();

        // The handler stores the line with the key of the homeserver the event was read from.
        if let Err(e) = self
            .event_handler()
            .handle(event, self.homeserver_id())
            .await
        {
            span.record("otel.status_code", "ERROR");
            span.record("otel.status_message", tracing::field::display(&e));

            self.handle_error(event, e).await?;
        } else {
            span.record("otel.status_code", "OK");
        }

        Ok(())
    }
}

/// Runs `run_internal`, a run of the processor `instance_name`, on its own task, and waits for
/// it to end.
///
/// A run that takes longer than `slow_run_threshold` is logged as slow, again after each
/// further threshold, and still waited for: it is not stopped, so the next run cannot start
/// next to it. A run that never returns therefore holds up its loop for good.
///
/// `homeserver` is the homeserver the run is bound to, named in its span. The retry processor,
/// whose run retries every homeserver's entries, names none.
pub(crate) async fn run_on_own_task(
    instance_name: &'static str,
    homeserver: Option<&PubkyId>,
    slow_run_threshold: Duration,
    run_internal: impl Future<Output = Result<(), EventProcessorError>> + Send + 'static,
) -> Result<(), RunError> {
    let homeserver = homeserver.map(tracing::field::display);
    let span = tracing::info_span!(
        "event_processor.run",
        service = %instance_name,
        homeserver,
    );
    let started = tokio::time::Instant::now();
    let mut handle = tokio::spawn(run_internal.instrument(span));

    let join_result = loop {
        match tokio::time::timeout(slow_run_threshold, &mut handle).await {
            Ok(join_result) => break join_result,
            Err(_) => warn!(
                service = %instance_name,
                homeserver,
                running_for_secs = started.elapsed().as_secs(),
                "Event processor run is slow; waiting for it to finish"
            ),
        }
    };

    // The JoinError can be:
    // - join_error.is_panic() => panic by the inner future
    // - join_error.is_cancelled() => inner future was abruptly interrupted, for example
    //   - JoinHandle::abort() is called on the handle
    //   - the Tokio runtime is shut down
    // In our model, we don't trigger such interruptions. Instead we use the shutdown signal
    // to gracefully stop the event processing loop. Therefore we consider all JoinErrors as panics.
    let run_internal_result = join_result
        .inspect_err(|je| {
            error!(
                service = %instance_name,
                homeserver,
                error = ?je,
                "Event processor JoinError"
            )
        })
        .map_err(|_| RunError::Panicked)?;

    match run_internal_result {
        Ok(()) => Ok(()),
        Err(e) => {
            error!(
                service = %instance_name,
                homeserver,
                error = ?e,
                "Event processor failed"
            );
            Err(RunError::Internal(e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AN_HOUR: Duration = Duration::from_secs(3_600);

    /// A run that panics is reported as such, and does not take its caller down.
    #[tokio::test]
    async fn a_run_that_panics_is_reported_as_panicked() {
        let result =
            run_on_own_task("Test", None, AN_HOUR, async { panic!("the run panics") }).await;

        assert!(matches!(result, Err(RunError::Panicked)), "{result:?}");
    }

    /// A run that fails returns its error.
    #[tokio::test]
    async fn a_run_that_fails_returns_its_error() {
        let failing = async { Err(EventProcessorError::Generic("the run fails".into())) };

        let result = run_on_own_task("Test", None, AN_HOUR, failing).await;

        assert!(
            matches!(
                &result,
                Err(RunError::Internal(EventProcessorError::Generic(message)))
                    if message == "the run fails"
            ),
            "{result:?}"
        );
    }

    /// A run past its threshold is waited for, not stopped. The warning is the only sign of a
    /// run that never returns, so it repeats after every threshold, with how long the run has
    /// been going.
    #[tokio::test(start_paused = true)]
    #[tracing_test::traced_test]
    async fn a_slow_run_is_logged_at_every_threshold_and_waited_for() {
        let slow = async {
            tokio::time::sleep(Duration::from_secs(250)).await;
            Ok(())
        };

        let result = run_on_own_task("Test", None, Duration::from_secs(60), slow).await;

        assert!(result.is_ok(), "{result:?}");
        logs_assert(|lines| {
            for secs in [60, 120, 180, 240] {
                let field = format!("running_for_secs={secs}");
                if !lines
                    .iter()
                    .any(|line| line.contains(" WARN ") && line.contains(&field))
                {
                    return Err(format!("no WARN line with {field}"));
                }
            }
            Ok(())
        });
    }
}
