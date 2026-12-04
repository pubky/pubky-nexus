//! The Retry hooks: how an Indexer's own [`Run`] hands an Event its Handler failed on back to
//! the Indexer, to be handled again later.
//!
//! Use them when your Run should set a failed Event aside for a Retry and go on with its
//! Batch, instead of failing. Retry is opt-in: implement [`RetryableError`] for your error
//! type and [`RetryQueue`] for your queue, and call [`dispatch_retryable_error`] from an
//! overridden [`Run::handle_error`], which fails fast by default. The crate sorts the failure
//! into a Missing dependency or a Transient failure; the queue, its timing and its limits are
//! the Indexer's.
//!
//! A Consumer ([`Watcher`](crate::Watcher)) has no Retry queue: what it does when its Handler
//! fails on an Event is in the docs of [`EventHandler::handle`](crate::EventHandler::handle).

use tracing::{debug, warn};

#[cfg(doc)]
use crate::run::Run;

/// Sorts a Handler's failure for [`dispatch_retryable_error`].
///
/// Opt-in: [`Run`] does not require it. A Run that hands failed Events back for a Retry
/// implements it for its error type and calls `dispatch_retryable_error` from an overridden
/// [`handle_error`](Run::handle_error).
pub trait RetryableError: std::fmt::Display + Send + Sync {
    /// Whether the Run should stop, and the error be returned to the caller, instead of
    /// being handled as one Event's failure.
    /// [`dispatch_retryable_error`] checks it first.
    fn should_not_retry_now(&self) -> bool;

    /// Whether the failure is a Missing dependency: something the Event refers to has not
    /// been handled yet. Such an Event goes to [`RetryQueue::queue_missing_dependency`], any
    /// other to [`RetryQueue::queue_transient_failure`].
    fn is_missing_dependency(&self) -> bool;

    /// Whether the Event is worth a Retry. One that is not is dropped instead of reaching
    /// the [`RetryQueue`].
    fn should_enqueue_for_retry(&self) -> bool;
}

/// The Indexer's queue of Events to Retry. The implementation knows where an Event came
/// from, so it can tie the Retry to that Homeserver.
///
/// Used by [`dispatch_retryable_error`] once a failure is sorted as worth a Retry. The two
/// methods let an implementation schedule a Missing dependency and a Transient failure
/// differently. The queue, its timing and its limits are the Indexer's.
#[async_trait::async_trait]
pub trait RetryQueue<E, Err>: Send + Sync {
    /// Queues an Event whose failure is a Missing dependency
    /// ([`RetryableError::is_missing_dependency`]).
    async fn queue_missing_dependency(&self, event: &E) -> Result<(), Err>;

    /// Queues an Event whose failure is a Transient failure: any other one worth a Retry
    /// ([`RetryableError::should_enqueue_for_retry`]).
    async fn queue_transient_failure(&self, event: &E) -> Result<(), Err>;
}

/// Sorts `error`, a Handler's failure on `event`, with [`RetryableError`], and hands the
/// Event to `queue` when it is worth a Retry.
///
/// - An error that should not be retried now is returned, so the caller stops its Batch.
/// - One not worth a Retry is dropped.
/// - Otherwise the Event is queued on `queue`, as a Missing dependency or as a Transient
///   failure. Without a queue it is dropped.
///
/// Opt-in: call it from an overridden [`Run::handle_error`]. The default
/// `handle_error` fails fast without requiring [`RetryableError`].
pub async fn dispatch_retryable_error<E, Err>(
    event: &E,
    error: Err,
    queue: Option<&dyn RetryQueue<E, Err>>,
) -> Result<(), Err>
where
    E: Sync,
    Err: RetryableError,
{
    if error.should_not_retry_now() {
        warn!(error = %error, "Got should-not-retry-now error, stopping batch");
        return Err(error);
    }

    if !error.should_enqueue_for_retry() {
        debug!(error = %error, "Error not worth retrying, skipping event");
        return Ok(());
    }

    let Some(queue) = queue else {
        return Ok(());
    };

    if error.is_missing_dependency() {
        queue.queue_missing_dependency(event).await
    } else {
        warn!(error = %error, "Transient error, queuing event for retry");
        queue.queue_transient_failure(event).await
    }
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::sync::Mutex;

    use super::{dispatch_retryable_error, RetryQueue, RetryableError};
    use crate::{EventType, FeedEvent};

    /// A Handler's failure of each kind `dispatch_retryable_error` sorts, and the failure of
    /// the Retry queue itself.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Failure {
        StopNow,
        NotWorthARetry,
        MissingDependency,
        Transient,
        QueueDown,
    }

    impl fmt::Display for Failure {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{self:?}")
        }
    }

    impl RetryableError for Failure {
        fn should_not_retry_now(&self) -> bool {
            matches!(self, Self::StopNow)
        }

        fn is_missing_dependency(&self) -> bool {
            matches!(self, Self::MissingDependency)
        }

        /// `StopNow` is not worth a Retry either, so it tells which check comes first.
        fn should_enqueue_for_retry(&self) -> bool {
            matches!(self, Self::MissingDependency | Self::Transient)
        }
    }

    /// The method of the Retry queue an Event was queued with.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum QueuedAs {
        MissingDependency,
        TransientFailure,
    }

    /// A Retry queue that records what it is given, or fails when it is `down`.
    #[derive(Default)]
    struct Queue {
        queued: Mutex<Vec<(QueuedAs, FeedEvent)>>,
        down: bool,
    }

    impl Queue {
        fn queue(&self, queued_as: QueuedAs, event: &FeedEvent) -> Result<(), Failure> {
            if self.down {
                return Err(Failure::QueueDown);
            }
            self.queued.lock().unwrap().push((queued_as, event.clone()));
            Ok(())
        }

        fn queued(&self) -> Vec<(QueuedAs, FeedEvent)> {
            self.queued.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl RetryQueue<FeedEvent, Failure> for Queue {
        async fn queue_missing_dependency(&self, event: &FeedEvent) -> Result<(), Failure> {
            self.queue(QueuedAs::MissingDependency, event)
        }

        async fn queue_transient_failure(&self, event: &FeedEvent) -> Result<(), Failure> {
            self.queue(QueuedAs::TransientFailure, event)
        }
    }

    fn event() -> FeedEvent {
        FeedEvent::new(EventType::Put, "pubky://a/pub/x")
    }

    /// An error that should not be retried now is returned, so the caller stops its Batch,
    /// and the Event is not queued. That check comes first: the error is not worth a Retry
    /// either, and is not dropped as one.
    #[tokio::test]
    async fn an_error_that_should_not_be_retried_now_is_returned() {
        let queue = Queue::default();

        let result = dispatch_retryable_error(&event(), Failure::StopNow, Some(&queue)).await;

        assert_eq!(result, Err(Failure::StopNow));
        assert_eq!(queue.queued(), []);
    }

    /// An Event whose failure is not worth a Retry is dropped: it does not reach the Retry
    /// queue, and the caller goes on with its Batch.
    #[tokio::test]
    async fn an_event_not_worth_a_retry_is_dropped() {
        let queue = Queue::default();

        let result =
            dispatch_retryable_error(&event(), Failure::NotWorthARetry, Some(&queue)).await;

        assert_eq!(result, Ok(()));
        assert_eq!(queue.queued(), []);
    }

    /// Without a Retry queue, an Event worth a Retry is dropped, and the caller goes on with
    /// its Batch.
    #[tokio::test]
    async fn without_a_queue_an_event_worth_a_retry_is_dropped() {
        for failure in [Failure::MissingDependency, Failure::Transient] {
            let result = dispatch_retryable_error(&event(), failure, None).await;

            assert_eq!(result, Ok(()), "{failure}");
        }
    }

    #[tokio::test]
    async fn a_missing_dependency_is_queued_as_one() {
        let queue = Queue::default();

        let result =
            dispatch_retryable_error(&event(), Failure::MissingDependency, Some(&queue)).await;

        assert_eq!(result, Ok(()));
        assert_eq!(queue.queued(), [(QueuedAs::MissingDependency, event())]);
    }

    #[tokio::test]
    async fn a_transient_failure_is_queued_as_one() {
        let queue = Queue::default();

        let result = dispatch_retryable_error(&event(), Failure::Transient, Some(&queue)).await;

        assert_eq!(result, Ok(()));
        assert_eq!(queue.queued(), [(QueuedAs::TransientFailure, event())]);
    }

    /// A Retry queue that fails has its own error returned, in place of the Handler's.
    #[tokio::test]
    async fn the_error_of_a_queue_that_fails_is_returned() {
        let queue = Queue {
            down: true,
            ..Queue::default()
        };

        for failure in [Failure::MissingDependency, Failure::Transient] {
            let result = dispatch_retryable_error(&event(), failure, Some(&queue)).await;

            assert_eq!(result, Err(Failure::QueueDown), "{failure}");
        }
    }
}
