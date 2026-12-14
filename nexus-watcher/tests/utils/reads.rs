//! Reads a homeserver's users through the watcher's per-user processor, for the test
//! harnesses.
//!
//! The watcher reads users side by side, in no order a test could rely on. Here they are
//! read one event at a time, always the event the homeserver stored first, so a test that
//! writes as several users sees their events handled in the order they were written, on
//! every run.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use nexus_common::models::user::UserHsCursor;
use nexus_watcher::events::retry::RetryScheduler;
use nexus_watcher::events::EventHandler;
use nexus_watcher::homeserver::HomeserverClient;
use nexus_watcher::service::user_hs_resolver::get_user_ids_by_homeserver;
use nexus_watcher::service::{ReadOutcome, UserEventProcessor};
use pubky::PublicKey;
use pubky_social_specs::PubkyId;
use tokio::sync::watch::Receiver;

/// What a test's reads go through: the client, handler and retry scheduler the watcher's
/// user tasks share.
pub struct UserReads {
    pub event_handler: Arc<dyn EventHandler>,
    pub client: Arc<dyn HomeserverClient>,
    pub retry_scheduler: Arc<RetryScheduler>,
    pub shutdown_rx: Receiver<bool>,
}

impl UserReads {
    /// Reads every event the users bound to `homeserver_id` have not been read up to, one
    /// at a time and in the order the homeserver stored them.
    ///
    /// A user whose read fails is left where they are, for a later call, and the others are
    /// read on, unless the failure is one that stops reads for now: that one is returned.
    pub async fn read_homeserver(&self, homeserver_id: &PubkyId) -> Result<()> {
        // Users whose next event cannot be read in this call
        let mut left: HashSet<String> = HashSet::new();
        while let Some(user_pk) = self
            .user_with_the_oldest_event(homeserver_id, &left)
            .await?
        {
            let user_id = user_pk.z32();
            let processor = UserEventProcessor::new(
                homeserver_id.clone(),
                user_pk,
                1,
                self.event_handler.clone(),
                self.client.clone(),
                self.retry_scheduler.clone(),
                self.shutdown_rx.clone(),
            );
            match processor.read().await {
                Ok(ReadOutcome::More) => {}
                // Not read: the user is no longer read on this homeserver
                Ok(ReadOutcome::Idle | ReadOutcome::CaughtUp) => {
                    left.insert(user_id);
                }
                Err(e) if e.should_not_retry_now() => return Err(anyhow!(e)),
                Err(_) => {
                    left.insert(user_id);
                }
            }
        }
        Ok(())
    }

    /// The user, of those bound to `homeserver_id` and not in `left`, whose next unread
    /// event the homeserver stored first, if any has one.
    async fn user_with_the_oldest_event(
        &self,
        homeserver_id: &PubkyId,
        left: &HashSet<String>,
    ) -> Result<Option<PublicKey>> {
        let mut oldest: Option<(u64, PublicKey)> = None;
        for user_id in get_user_ids_by_homeserver(homeserver_id).await? {
            if left.contains(&user_id) {
                continue;
            }
            let Ok(user_pk) = user_id.parse::<PublicKey>() else {
                continue;
            };
            let cursor = UserHsCursor::read(&[&user_id], homeserver_id).await?[0];
            // A user the homeserver does not know has nothing to read
            let Ok(events) = self
                .client
                .user_events(homeserver_id, &user_pk, cursor, 1)
                .await
            else {
                continue;
            };
            let Some(event) = events.first() else {
                continue;
            };
            if oldest
                .as_ref()
                .is_none_or(|(oldest_cursor, _)| event.cursor < *oldest_cursor)
            {
                oldest = Some((event.cursor, user_pk));
            }
        }
        Ok(oldest.map(|(_, user_pk)| user_pk))
    }
}
