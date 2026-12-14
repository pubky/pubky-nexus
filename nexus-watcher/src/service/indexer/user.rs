use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock};

use crate::errors::EventProcessorError;
use crate::events::Event;
use crate::homeserver::{HomeserverClient, HsStreamEvent};
use nexus_common::models::user::UserHsCursor;
use opentelemetry::metrics::Counter;
use opentelemetry::{global, KeyValue};
use pubky::PublicKey;
use pubky_social_specs::PubkyId;
use tokio::sync::watch::Receiver;
use tracing::{debug, error, info, warn};

use super::hs_mapping::HsMapping;
use super::TEventProcessor;
use crate::events::retry::RetryScheduler;
use crate::events::EventHandler;

/// Counter for per-user stream events an External HS returned at or below the
/// ordering floor — a replay of already-indexed data, or a regression against an
/// earlier event in the same batch. The whole batch is rejected before any handler
/// runs. Labelled by `hs_id` only to avoid per-user metric cardinality.
static OUT_OF_ORDER_CURSOR_EXTERNAL_HS: LazyLock<Counter<u64>> = LazyLock::new(|| {
    global::meter(crate::METER_NAME)
        .u64_counter("watcher.external_hs.cursor.out_of_order")
        .with_description("Per-user stream events a homeserver returned out of cursor order")
        .build()
});

/// How many times in a row one event's content fetch may be rate limited. Each time but the
/// last, the read ends at the event, which the next read fetches again, so the user's events
/// stay in order. The last time, the event is queued for retry like any transient failure and
/// the read goes on: a file can point at any host, and one that always answers 429 must not
/// hold up its user's stream for good.
pub const RATE_LIMITED_FETCH_ATTEMPTS: u32 = 5;

/// What one read of a user's event stream found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadOutcome {
    /// Nothing was read: the user has no new events, is no longer read on this homeserver,
    /// or the watcher is shutting down.
    Idle,
    /// Events were read, fewer than the limit, so the user is caught up.
    CaughtUp,
    /// As many events as the limit were read, so more are likely waiting.
    More,
}

/// Reads one user's events from the homeserver they are hosted on, through its per-user
/// `/events-stream` endpoint, from the user's own cursor.
pub struct UserEventProcessor {
    /// The homeserver the user's events are fetched from
    homeserver_id: PubkyId,
    user_pk: PublicKey,
    /// `user_pk` in z32, as the graph and the cursor key name the user
    user_id: String,

    /// Max events the homeserver will send before closing the stream, so one read is bounded
    limit: u16,

    event_handler: Arc<dyn EventHandler>,
    client: Arc<dyn HomeserverClient>,

    /// Scheduler used to enqueue failed events onto the retry queue
    retry_scheduler: Arc<RetryScheduler>,

    shutdown_rx: Receiver<bool>,

    /// How many times in a row the content fetch of the event the cursor stands before was
    /// rate limited, see [`RATE_LIMITED_FETCH_ATTEMPTS`]
    rate_limited_fetches: AtomicU32,
}

impl UserEventProcessor {
    pub fn new(
        homeserver_id: PubkyId,
        user_pk: PublicKey,
        limit: u16,
        event_handler: Arc<dyn EventHandler>,
        client: Arc<dyn HomeserverClient>,
        retry_scheduler: Arc<RetryScheduler>,
        shutdown_rx: Receiver<bool>,
    ) -> Self {
        Self {
            homeserver_id,
            user_id: user_pk.z32(),
            user_pk,
            limit,
            event_handler,
            client,
            retry_scheduler,
            shutdown_rx,
            rate_limited_fetches: AtomicU32::new(0),
        }
    }

    /// Reads the user's events past their stored cursor, at most `limit` of them, handles
    /// them in order and stores the cursor of the last one handled.
    ///
    /// An error ends the read at the event it came from. The cursor stays before that event,
    /// so the next read starts from it. A cursor that could not be stored fails the read too:
    /// the next read starts from where this one did, and must not follow at once.
    #[tracing::instrument(
        name = "dx.user_events.process",
        skip_all,
        fields(homeserver = %self.homeserver_id, user_id = %self.user_id)
    )]
    pub async fn read(&self) -> Result<ReadOutcome, EventProcessorError> {
        if *self.shutdown_rx.borrow() {
            debug!("Shutdown detected; not reading");
            return Ok(ReadOutcome::Idle);
        }

        let hs_id: &str = self.homeserver_id.as_ref();
        let user_id = self.user_id.as_str();
        let cursor = UserHsCursor::read(&[user_id], hs_id).await?[0];

        let stream_events = self
            .client
            .user_events(&self.homeserver_id, &self.user_pk, cursor, self.limit)
            .await?;
        if stream_events.is_empty() {
            return Ok(ReadOutcome::Idle);
        }
        let outcome = if stream_events.len() < self.limit as usize {
            ReadOutcome::CaughtUp
        } else {
            ReadOutcome::More
        };

        // The mapping may have changed since this user's task was started, and while the
        // events were fetched. Events fetched from a homeserver the user is no longer read on
        // are left alone, cursor included: after a move they may be the wipe of what the user
        // took along.
        let mapping = HsMapping::stored(user_id, hs_id).await?;
        if !HsMapping::reads_here(mapping.as_ref()) {
            info!(
                ?mapping,
                action = "skip_user",
                "User's mapping to this homeserver is stale, points to another homeserver or is gone; leaving the fetched events unread",
            );
            return Ok(ReadOutcome::Idle);
        }

        let (latest_cursor, result) = self.process_user_events(cursor, stream_events).await;

        let stored = match latest_cursor {
            Some(cursor_val) => UserHsCursor::write(user_id, hs_id, cursor_val)
                .await
                .inspect_err(|write_err| {
                    error!(
                        %cursor_val, ?write_err,
                        "Cursor persist failed; events may be re-processed by the next read",
                    )
                }),
            None => Ok(()),
        };

        // The batch's own error says more than the write's, so it comes first.
        result?;
        stored?;
        Ok(outcome)
    }

    /// Processes already-fetched events of the user's stream.
    ///
    /// `persisted_cursor` is the user's currently stored cursor for this
    /// homeserver; it acts as the initial ordering floor so that events at or
    /// below what we have already indexed are rejected. The complete batch is
    /// validated before any handler runs.
    ///
    /// Returns the latest cursor that is safe to persist, plus the processing
    /// result. Cursor advancement is intentionally skipped for `UserIdMismatch`
    /// and handler errors so those events are fetched again by the next read.
    async fn process_user_events(
        &self,
        persisted_cursor: u64,
        stream_events: Vec<HsStreamEvent>,
    ) -> (Option<u64>, Result<(), EventProcessorError>) {
        let hs_id: &str = self.homeserver_id.as_ref();
        let user_id = self.user_id.as_str();

        let mut cursor_floor = persisted_cursor;
        for stream_event in &stream_events {
            let cursor_id = stream_event.cursor;
            if cursor_id <= cursor_floor {
                OUT_OF_ORDER_CURSOR_EXTERNAL_HS
                    .add(1, &[KeyValue::new("hs_id", hs_id.to_string())]);
                return (
                    None,
                    Err(EventProcessorError::EventCursorOutOfOrder {
                        hs_id: hs_id.into(),
                        user_id: user_id.into(),
                        cursor: cursor_id,
                        cursor_floor,
                    }),
                );
            }
            cursor_floor = cursor_id;
        }

        let mut latest_cursor: Option<u64> = None;

        for stream_event in stream_events {
            if *self.shutdown_rx.borrow() {
                debug!("Shutdown detected; exiting event loop");
                break;
            }

            let cursor_id = stream_event.cursor;

            // External homeservers must not index another user's URI.
            // Validate the raw resource before [Event::from_stream_event],
            // because a foreign user PK with an unsupported path would
            // return Ok(None) thus skipping but also advancing latest_cursor.
            if let Err(err) = self.validate_user_id(&stream_event) {
                return (latest_cursor, Err(err));
            }

            match Event::from_stream_event(&stream_event) {
                Ok(Some(event)) => {
                    if let Err(err) = self.handle_event(&event).await {
                        return (latest_cursor, Err(err));
                    }
                }
                Ok(None) => { /* resource not handled by Nexus, skip */ }
                Err(e) => {
                    error!(
                        %cursor_id,
                        error = %e,
                        "Skipping unparseable stream event"
                    );
                }
            }

            // Advance after successful handling, unsupported resources, or
            // logged parse errors. UserIdMismatch and handler errors return
            // before this point, so their cursor is not persisted.
            latest_cursor = Some(cursor_id);
            // The next event's content fetch has not been rate limited yet.
            self.rate_limited_fetches.store(0, Ordering::Relaxed);
        }

        (latest_cursor, Ok(()))
    }

    fn validate_user_id(&self, stream_event: &HsStreamEvent) -> Result<(), EventProcessorError> {
        let event_user_id = stream_event.owner().z32();
        if event_user_id != self.user_id {
            return Err(EventProcessorError::UserIdMismatch {
                hs_id: self.homeserver_id.to_string(),
                expected_user_id: self.user_id.clone(),
                event_user_id,
            });
        }

        Ok(())
    }

    /// Counts one more rate-limited content fetch of the event the cursor stands before, and
    /// says whether the read ends there, leaving the event to the next read.
    fn ends_read_on_rate_limited_fetch(&self) -> bool {
        let attempts = self.rate_limited_fetches.fetch_add(1, Ordering::Relaxed) + 1;
        attempts < RATE_LIMITED_FETCH_ATTEMPTS
    }
}

#[async_trait::async_trait]
impl TEventProcessor for UserEventProcessor {
    fn event_handler(&self) -> &Arc<dyn EventHandler> {
        &self.event_handler
    }

    fn retry_scheduler(&self) -> Option<&Arc<RetryScheduler>> {
        Some(&self.retry_scheduler)
    }

    fn homeserver_id(&self) -> &PubkyId {
        &self.homeserver_id
    }

    /// A rate-limited content fetch ends the read at its event instead of queueing it, until
    /// it has done so [`RATE_LIMITED_FETCH_ATTEMPTS`] times in a row. Only this user waits
    /// for the event, and their events stay in order.
    async fn handle_error(
        &self,
        event: &Event,
        error: EventProcessorError,
    ) -> Result<(), EventProcessorError> {
        if error.is_rate_limited_fetch() && self.ends_read_on_rate_limited_fetch() {
            warn!(
                event.uri = %event.uri, error = %error,
                "Content fetch rate limited; ending the read, the next one starts from this event",
            );
            return Err(error);
        }
        self.stop_or_queue(event, error).await
    }
}
