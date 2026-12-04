use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use tokio::time::Instant;

use crate::errors::EventProcessorError;
use crate::events::Event;
use nexus_common::models::homeserver::HsBlacklist;
use nexus_common::models::user::UserHsCursor;
use opentelemetry::metrics::Counter;
use opentelemetry::{global, KeyValue};
use pubky::{EventCursor, PublicKey};
use pubky_social_specs::PubkyId;
use pubky_watcher::protocol::{check_stream_cursors, check_stream_user_pubkey};
use pubky_watcher::{ProtocolViolation, StreamEvent, StreamReader};
use tokio::sync::watch::Receiver;
use tracing::{debug, error, info, warn};

use super::homeserver::HsMapping;

/// The paths a user's stream is read under: everything they publish.
const USER_EVENTS_PATH: &str = "/pub/";
use super::{event_span, handle_error, Run, RunOutcome};
use crate::events::retry::RetryScheduler;
use crate::events::Handler;
use crate::service::runner::{UserNotFoundBackoff, UserResumePoints};
use crate::service::user_hs_resolver;
use crate::service::KEY_BASED_SLOW_RUN_MARGIN;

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

/// Event processor for third-party (external) HSs, where the user-specific `/events-stream`
/// endpoint is used
pub struct KeyBasedEventProcessor {
    /// The HS endpoint this processor fetches events from, for the calls to it
    pub hs_pubkey: PublicKey,
    /// [`Self::hs_pubkey`] as text, for Nexus's own data
    pub hs_id: PubkyId,

    /// Max events the homeserver will send before closing the stream.
    /// Bounds execution time per user, preventing timeout and starvation.
    pub limit: u16,

    pub event_handler: Arc<Handler>,
    pub client: Arc<dyn StreamReader>,
    pub user_not_found_backoff: Arc<UserNotFoundBackoff>,

    /// HS PKs that should not be indexed. Defense-in-depth: the runner already
    /// excludes these from `homeservers`, but the processor refuses to run for a
    /// blacklisted HS too.
    pub hs_blacklist: HsBlacklist,

    /// Scheduler used to enqueue failed events onto the retry queue
    pub retry_scheduler: Arc<RetryScheduler>,

    pub shutdown_rx: Receiver<bool>,

    /// Where this homeserver's runs start, so a run that stops at its budget leaves the next
    /// run the users it did not reach
    pub user_resume_points: Arc<UserResumePoints>,

    /// How long a run may spend on this homeserver, so it cannot hold up the other
    /// homeservers of the external loop. Once spent, the run stops after the event in
    /// progress, keeps the cursors it reached, starts no other user, and ends with
    /// [`RunOutcome::BudgetSpent`].
    pub budget: Duration,
}

#[async_trait::async_trait]
impl Run<Event, EventProcessorError> for KeyBasedEventProcessor {
    fn instance_name(&self) -> &'static str {
        "KeyBasedEventProcessor"
    }

    fn hs_pubkey(&self) -> &PublicKey {
        &self.hs_pubkey
    }

    async fn handle(&self, event: &Event) -> Result<(), EventProcessorError> {
        self.event_handler.handle(event, &self.hs_pubkey).await
    }

    async fn handle_error(
        &self,
        event: &Event,
        error: EventProcessorError,
    ) -> Result<(), EventProcessorError> {
        handle_error(event, error, Some(&self.retry_scheduler), &self.hs_id).await
    }

    fn event_span(&self, event: &Event) -> tracing::Span {
        event_span(event)
    }

    async fn run_internal(self: Arc<Self>) -> Result<RunOutcome, EventProcessorError> {
        let hs_id = self.hs_id.to_string();

        // Blacklisted HSs must never be indexed. The runner already excludes
        // them from `homeservers`, so reaching here is unexpected.
        if self.hs_blacklist.is_blacklisted(&hs_id) {
            error!(action = "abort_hs", "Refusing to process blacklisted HS");
            return Err(EventProcessorError::HsBlacklisted { hs_id });
        }

        let deadline = Instant::now() + self.budget;

        let mut users = self
            .resolve_users_with_cursors()
            .await
            .inspect_err(|e| error!(error = ?e, "Failed to resolve users"))?;

        if users.is_empty() {
            debug!("No users, skipping");
            return Ok(RunOutcome::Completed);
        }

        info!(user_count = users.len(), "Found users");
        self.user_resume_points.order(&hs_id, &mut users).await;

        for (index, (user_pubkey, cursor)) in users.iter().enumerate() {
            if *self.shutdown_rx.borrow() {
                debug!("Shutdown detected; stopping user iteration");
                return Ok(RunOutcome::Completed);
            }
            let user_id = user_pubkey.z32();

            // Users whose event fetch previously returned 404 are skipped for an
            // increasing number of runs (see `UserNotFoundBackoff`).
            if self.user_not_found_backoff.consume_skip(user_pubkey).await {
                debug!(
                    %user_id, action = "skip_user",
                    "Skipping user due to prior 404 (NotFound404) backoff",
                );
                continue;
            }

            match self.process_user(user_pubkey, *cursor, deadline).await {
                Ok(()) => {
                    self.user_not_found_backoff
                        .record_success(user_pubkey)
                        .await
                }
                Err(err) => {
                    if err.should_not_retry_now() {
                        error!(
                            %user_id, action = "abort_hs", ?err,
                            "Got should-not-retry-now error while processing user; aborting homeserver run",
                        );
                        return Err(err);
                    }

                    if err.is_not_found() {
                        self.user_not_found_backoff
                            .record_failure(user_pubkey)
                            .await;
                        warn!(
                            %user_id, action = "skip_user", ?err,
                            "User event fetch returned 404; backing off this user for future runs",
                        );
                    } else {
                        error!(
                            %user_id, action = "skip_user", ?err,
                            "Got error while processing user; continuing with next user",
                        );
                    }
                }
            }

            // Checked after a user, not before, so a run makes progress even when finding its
            // users spent the budget. A batch the budget cut short also ends here.
            if Instant::now() >= deadline {
                info!(
                    action = "stop_hs",
                    budget_secs = self.budget.as_secs(),
                    users_left = users.len() - index - 1,
                    "Run budget spent; the next run starts from the next user",
                );
                self.user_resume_points
                    .record_stop_after(&hs_id, &users, index)
                    .await;
                return Ok(RunOutcome::BudgetSpent);
            }
        }

        self.user_resume_points.record_full_pass(&hs_id).await;
        Ok(RunOutcome::Completed)
    }

    fn slow_run_threshold(&self) -> Option<Duration> {
        Some(self.budget + KEY_BASED_SLOW_RUN_MARGIN)
    }
}

impl KeyBasedEventProcessor {
    /// Resolves monitored users on this homeserver and reads their cursors from Redis.
    #[tracing::instrument(name = "dx.users.resolve", skip_all)]
    async fn resolve_users_with_cursors(
        &self,
    ) -> Result<Vec<(PublicKey, EventCursor)>, EventProcessorError> {
        let hs_id: &str = self.hs_id.as_ref();
        let user_ids = user_hs_resolver::get_user_ids_by_homeserver(hs_id).await?;
        debug!(user_count = user_ids.len(), "Resolved users");

        let mut valid_users: Vec<(PublicKey, &str)> = Vec::with_capacity(user_ids.len());
        for user_id in &user_ids {
            let Ok(user_pk) = user_id.parse::<PublicKey>() else {
                warn!(%user_id, "Invalid user public key, skipping");
                continue;
            };
            valid_users.push((user_pk, user_id.as_str()));
        }

        let user_id_strs: Vec<&str> = valid_users.iter().map(|(_, id)| *id).collect();
        let cursors = UserHsCursor::read(&user_id_strs, hs_id).await?;

        let users = valid_users
            .into_iter()
            .zip(cursors)
            .map(|((pk, _), cursor)| (pk, EventCursor::new(cursor)))
            .collect();

        Ok(users)
    }

    /// Subscribes to the event stream for a single user and processes incoming events.
    ///
    /// Each user gets their own `limit` budget, ensuring fair progress regardless
    /// of how many events other users have produced.
    #[tracing::instrument(name = "dx.user_events.process", skip_all, fields(user_id = %user_pubkey.z32()))]
    async fn process_user(
        &self,
        user_pubkey: &PublicKey,
        cursor: EventCursor,
        deadline: Instant,
    ) -> Result<(), EventProcessorError> {
        let hs_id: &str = self.hs_id.as_ref();
        let stream_events = self
            .client
            .read_stream(
                &self.hs_pubkey,
                user_pubkey,
                cursor,
                self.limit,
                USER_EVENTS_PATH,
            )
            .await?;

        let user_id = user_pubkey.z32();
        if stream_events.is_empty() {
            return Ok(());
        }

        // The run listed its users when it started and reaches each one later, so the
        // mapping may have changed since. Events fetched from a homeserver the user is no
        // longer read on are left alone, cursor included: after a move they may be the
        // wipe of what the user took along.
        let mapping = HsMapping::stored(&user_id, &self.hs_id).await?;
        if !HsMapping::reads_here(mapping.as_ref()) {
            info!(
                %user_id, ?mapping, action = "skip_user",
                "User's mapping to this homeserver is stale, points to another homeserver or is gone; leaving the fetched events unread",
            );
            return Ok(());
        }

        let (latest_cursor, result) = self
            .process_user_events(hs_id, user_pubkey, cursor, stream_events, deadline)
            .await;

        if let Some(cursor_val) = latest_cursor {
            if let Err(write_err) = UserHsCursor::write(&user_id, hs_id, cursor_val.id()).await {
                error!(
                    %user_id, %cursor_val, ?write_err,
                    "Best-effort cursor persist failed; events may be re-processed on next run",
                );
            }
        }

        result
    }

    /// Processes already-fetched events for a single user stream.
    ///
    /// `persisted_cursor` is the user's currently stored cursor for this
    /// homeserver; it acts as the initial ordering floor so that events at or
    /// below what we have already indexed are rejected. The complete batch goes
    /// through the Protocol check of its cursors before any handler runs.
    ///
    /// Returns the latest cursor that is safe to persist, plus the processing
    /// result. Cursor advancement is intentionally skipped for `UserIdMismatch`
    /// and handler errors so those events are fetched again on the next run.
    async fn process_user_events(
        &self,
        hs_id: &str,
        user_pk: &PublicKey,
        persisted_cursor: EventCursor,
        stream_events: Vec<StreamEvent>,
        deadline: Instant,
    ) -> (Option<EventCursor>, Result<(), EventProcessorError>) {
        let user_id = user_pk.z32();
        if *self.shutdown_rx.borrow() {
            debug!(%user_id, "Shutdown detected; exiting event loop");
            return (None, Ok(()));
        }

        if let Err(violation) = check_stream_cursors(user_pk, persisted_cursor, &stream_events) {
            let (cursor_floor, cursor) = match violation {
                ProtocolViolation::CursorNotAdvanced { previous, got, .. } => {
                    (previous.id(), got.id())
                }
                // Never reached: `check_stream_cursors` returns no other violation.
                _ => (
                    persisted_cursor.id(),
                    stream_events
                        .first()
                        .map_or(persisted_cursor.id(), |event| event.cursor.id()),
                ),
            };
            OUT_OF_ORDER_CURSOR_EXTERNAL_HS.add(1, &[KeyValue::new("hs_id", hs_id.to_string())]);
            return (
                None,
                Err(EventProcessorError::EventCursorOutOfOrder {
                    hs_id: hs_id.into(),
                    user_id,
                    cursor,
                    cursor_floor,
                }),
            );
        }

        let mut latest_cursor: Option<EventCursor> = None;

        for stream_event in stream_events {
            if *self.shutdown_rx.borrow() {
                debug!(%user_id, "Shutdown detected; exiting event loop");
                break;
            }

            // External homeservers must not index another user's URI.
            // Check the Event's User pubkey before [Event::from_stream_event],
            // because an Event of another User pubkey on an unsupported path would
            // return Ok(None) thus skipping but also advancing latest_cursor.
            if check_stream_user_pubkey(user_pk, &stream_event).is_err() {
                return (
                    latest_cursor,
                    Err(EventProcessorError::UserIdMismatch {
                        hs_id: hs_id.into(),
                        expected_user_id: user_id,
                        event_user_id: stream_event.user_pubkey().z32(),
                    }),
                );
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
                        %user_id,
                        cursor_id = %stream_event.cursor,
                        error = %e,
                        "Skipping unparseable stream event"
                    );
                }
            }

            // Advance after successful handling, unsupported resources, or
            // logged parse errors. UserIdMismatch and handler errors return
            // before this point, so their cursor is not persisted.
            latest_cursor = Some(stream_event.cursor);

            // Checked after an event, not before, so every fetched batch makes progress even
            // when the fetch alone spent the budget.
            if Instant::now() >= deadline {
                debug!(%user_id, "Run budget spent; leaving the rest of the batch to the next run");
                break;
            }
        }

        (latest_cursor, Ok(()))
    }
}
