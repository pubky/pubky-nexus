use std::sync::Arc;
use std::time::Duration;

use crate::errors::EventProcessorError;
use crate::events::Event;
use crate::homeserver::{HomeserverClient, HsStreamEvent};
use nexus_common::models::homeserver::HsBlacklist;
use nexus_common::models::user::UserHsCursor;
use nexus_hs_reader::key_based::{
    HomeserverUsers, KeyBasedReader, ReadError, ReadsHere, UserCursors, UserEvents,
};
use pubky_social_specs::PubkyId;
use tokio::sync::watch::Receiver;
use tracing::{error, info};

use super::homeserver::HsMapping;
use super::{RunOutcome, TEventProcessor};
use crate::events::retry::RetryScheduler;
use crate::events::EventHandler;
use crate::service::runner::{UserNotFoundBackoff, UserResumePoints};
use crate::service::user_hs_resolver;
use crate::service::KEY_BASED_SLOW_RUN_MARGIN;

/// Event processor for third-party (external) HSs, where the user-specific `/events-stream`
/// endpoint is used
pub struct KeyBasedEventProcessor {
    /// The HS endpoint this processor fetches events from
    pub homeserver_id: PubkyId,

    /// Max events the homeserver will send before closing the stream.
    /// Bounds execution time per user, preventing timeout and starvation.
    pub limit: u16,

    pub event_handler: Arc<dyn EventHandler>,
    pub client: Arc<dyn HomeserverClient>,
    pub user_not_found_backoff: Arc<UserNotFoundBackoff>,

    /// HS PKs that should not be indexed. Defense-in-depth: the runner already
    /// excludes these from `pre_run`, but the processor refuses to run for a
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
impl TEventProcessor for KeyBasedEventProcessor {
    fn event_handler(&self) -> &Arc<dyn EventHandler> {
        &self.event_handler
    }

    fn instance_name(&self) -> &'static str {
        "KeyBasedEventProcessor"
    }

    fn retry_scheduler(&self) -> Option<&Arc<RetryScheduler>> {
        Some(&self.retry_scheduler)
    }

    fn homeserver_id(&self) -> &PubkyId {
        &self.homeserver_id
    }

    async fn run_internal(self: Arc<Self>) -> Result<RunOutcome, EventProcessorError> {
        let hs_id = self.homeserver_id.to_string();

        // Blacklisted HSs must never be indexed. The runner already excludes
        // them from `pre_run`, so reaching here is unexpected.
        if self.hs_blacklist.is_blacklisted(&hs_id) {
            error!(action = "abort_hs", "Refusing to process blacklisted HS");
            return Err(EventProcessorError::HsBlacklisted { hs_id });
        }

        // A format-valid id need not be a curve point, and then no user's stream on it can
        // be read. That never changes, so the run stops here instead of failing every user.
        self.homeserver_id.to_public_key().map_err(|e| {
            EventProcessorError::SpecValidation(format!("{hs_id} is not a valid public key: {e}"))
        })?;

        // The shared key-based loop, with the watcher's answers to its lookups.
        let reader = KeyBasedReader {
            homeserver_id: self.homeserver_id.clone(),
            limit: self.limit,
            client: self.client.clone(),
            users: Arc::new(GraphAndKv),
            cursors: Arc::new(GraphAndKv),
            reads_here: Arc::new(GraphAndKv),
            events: Arc::new(HandledEvents(self.clone())),
            user_not_found_backoff: self.user_not_found_backoff.clone(),
            user_resume_points: self.user_resume_points.clone(),
            shutdown_rx: self.shutdown_rx.clone(),
            budget: self.budget,
            grouped: false,
            quiet: None,
            paths: None,
        };
        reader.run().await
    }

    fn slow_run_threshold(&self) -> Option<Duration> {
        Some(self.budget + KEY_BASED_SLOW_RUN_MARGIN)
    }
}

/// The watcher's answers to the key-based read's lookups: the users a homeserver serves and
/// whether each is still read there from the `HOSTED_BY` edges in Neo4j, cursors from Redis.
struct GraphAndKv;

#[async_trait::async_trait]
impl HomeserverUsers<EventProcessorError> for GraphAndKv {
    async fn users_on(&self, hs_id: &str) -> Result<Vec<String>, EventProcessorError> {
        Ok(user_hs_resolver::get_user_ids_by_homeserver(hs_id).await?)
    }
}

#[async_trait::async_trait]
impl UserCursors<EventProcessorError> for GraphAndKv {
    async fn read(&self, user_ids: &[&str], hs_id: &str) -> Result<Vec<u64>, EventProcessorError> {
        Ok(UserHsCursor::read(user_ids, hs_id).await?)
    }

    async fn write(
        &self,
        user_id: &str,
        hs_id: &str,
        cursor: u64,
    ) -> Result<(), EventProcessorError> {
        Ok(UserHsCursor::write(user_id, hs_id, cursor).await?)
    }
}

#[async_trait::async_trait]
impl ReadsHere<EventProcessorError> for GraphAndKv {
    async fn reads_here(
        &self,
        user_id: &str,
        hs_id: &PubkyId,
    ) -> Result<bool, EventProcessorError> {
        let mapping = HsMapping::stored(user_id, hs_id.as_ref()).await?;
        let reads_here = HsMapping::reads_here(mapping.as_ref());
        if !reads_here {
            info!(
                %user_id, ?mapping, action = "skip_user",
                "User's mapping to this homeserver is stale, points to another homeserver or is gone; leaving the fetched events unread",
            );
        }
        Ok(reads_here)
    }
}

/// Each event of a user's stream through the processor's [`EventHandler`]: parsed, and handled
/// when Nexus indexes its resource.
struct HandledEvents(Arc<KeyBasedEventProcessor>);

#[async_trait::async_trait]
impl UserEvents<EventProcessorError> for HandledEvents {
    async fn handle(
        &self,
        _hs_id: &str,
        user_id: &str,
        stream_event: &HsStreamEvent,
    ) -> Result<(), EventProcessorError> {
        match Event::from_stream_event(stream_event) {
            Ok(Some(event)) => self.0.handle_event(&event).await,
            Ok(None) => Ok(()), /* resource not handled by Nexus, skip */
            Err(e) => {
                error!(
                    %user_id,
                    cursor_id = %stream_event.cursor,
                    error = %e,
                    "Skipping unparseable stream event"
                );
                Ok(())
            }
        }
    }
}

impl ReadError for EventProcessorError {
    fn should_not_retry_now(&self) -> bool {
        EventProcessorError::should_not_retry_now(self)
    }

    fn is_not_found(&self) -> bool {
        EventProcessorError::is_not_found(self)
    }

    fn cursor_out_of_order(hs_id: &str, user_id: &str, cursor: u64, cursor_floor: u64) -> Self {
        Self::EventCursorOutOfOrder {
            hs_id: hs_id.into(),
            user_id: user_id.into(),
            cursor,
            cursor_floor,
        }
    }

    fn user_id_mismatch(hs_id: &str, expected_user_id: &str, event_user_id: String) -> Self {
        Self::UserIdMismatch {
            hs_id: hs_id.into(),
            expected_user_id: expected_user_id.into(),
            event_user_id,
        }
    }
}
