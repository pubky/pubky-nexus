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
use futures::StreamExt;
use nexus_common::db::PubkyConnector;
use nexus_common::models::user::UserHsCursor;
use nexus_watcher::events::retry::RetryScheduler;
use nexus_watcher::events::EventHandler;
use nexus_watcher::homeserver::HomeserverClient;
use nexus_watcher::service::user_hs_resolver::get_user_ids_by_homeserver;
use nexus_watcher::service::{ReadOutcome, UserEventProcessor};
use pubky::{EventCursor, PublicKey};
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
        let users = users_to_read(homeserver_id, left).await?;
        match self.asked_together(homeserver_id, &users).await {
            Asked::Nobody => Ok(None),
            Asked::User(user_pk) => Ok(Some(user_pk)),
            Asked::NoAnswer => Ok(self.asked_one_by_one(homeserver_id, &users).await),
        }
    }

    /// Asks the homeserver for the oldest unread event of all of `users` in one request per
    /// [`USERS_PER_REQUEST`] of them, where asking each user costs a request per user after
    /// every write of a test.
    ///
    /// The request is the harness's own, and asks for every event under `/pub/`, which the
    /// client may not. So nobody having an event there is an answer, and a user having one
    /// is an answer only when the client reads the same event as that user's next.
    async fn asked_together(&self, homeserver_id: &PubkyId, users: &[(PublicKey, u64)]) -> Asked {
        let mut oldest: Option<(u64, &(PublicKey, u64))> = None;
        for users in users.chunks(USERS_PER_REQUEST) {
            let Ok(event) = oldest_event_of(homeserver_id, users).await else {
                return Asked::NoAnswer;
            };
            let Some(event) = event else {
                continue;
            };
            let Some(user) = users.iter().find(|(pk, _)| *pk == event.resource.owner) else {
                return Asked::NoAnswer;
            };
            let cursor = event.cursor.id();
            if oldest
                .as_ref()
                .is_none_or(|(oldest_cursor, _)| cursor < *oldest_cursor)
            {
                oldest = Some((cursor, user));
            }
        }
        let Some((cursor, (user_pk, read_up_to))) = oldest else {
            return Asked::Nobody;
        };
        match self
            .client
            .user_events(homeserver_id, user_pk, *read_up_to, 1)
            .await
        {
            Ok(events) if events.first().is_some_and(|e| e.cursor == cursor) => {
                Asked::User(user_pk.clone())
            }
            _ => Asked::NoAnswer,
        }
    }

    /// Asks the homeserver for the next unread event of each of `users` through the client,
    /// and gives the user whose event it stored first.
    async fn asked_one_by_one(
        &self,
        homeserver_id: &PubkyId,
        users: &[(PublicKey, u64)],
    ) -> Option<PublicKey> {
        let mut oldest: Option<(u64, &PublicKey)> = None;
        for (user_pk, read_up_to) in users {
            // A user the homeserver does not know has nothing to read
            let Ok(events) = self
                .client
                .user_events(homeserver_id, user_pk, *read_up_to, 1)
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
        oldest.map(|(_, user_pk)| user_pk.clone())
    }
}

/// How many users one `/events-stream` request may name.
const USERS_PER_REQUEST: usize = 50;

/// What the homeserver answered when asked for the oldest unread event of several users.
enum Asked {
    /// None of them has an unread event.
    Nobody,
    /// This user's next unread event is the oldest.
    User(PublicKey),
    /// It did not say: it does not know one of the users, or the client reads other events
    /// than the ones asked for.
    NoAnswer,
}

/// The users bound to `homeserver_id` and not in `left`, each with the cursor they are read
/// up to.
async fn users_to_read(
    homeserver_id: &PubkyId,
    left: &HashSet<String>,
) -> Result<Vec<(PublicKey, u64)>> {
    let mut user_ids = Vec::new();
    let mut user_pks = Vec::new();
    for user_id in get_user_ids_by_homeserver(homeserver_id).await? {
        if left.contains(&user_id) {
            continue;
        }
        let Ok(user_pk) = user_id.parse::<PublicKey>() else {
            continue;
        };
        user_ids.push(user_id);
        user_pks.push(user_pk);
    }
    let user_ids: Vec<&str> = user_ids.iter().map(String::as_str).collect();
    let cursors = UserHsCursor::read(&user_ids, homeserver_id).await?;
    Ok(user_pks.into_iter().zip(cursors).collect())
}

/// The oldest event under `/pub/` that any of `users` has after their cursor, asked of the
/// homeserver in one `/events-stream` request. It fails when the homeserver does not know
/// one of the users.
async fn oldest_event_of(
    homeserver_id: &PubkyId,
    users: &[(PublicKey, u64)],
) -> Result<Option<pubky::Event>> {
    let pubky = PubkyConnector::get()?;
    let hs_pk = homeserver_id.to_public_key().map_err(|e| anyhow!(e))?;
    let users = users
        .iter()
        .map(|(user_pk, cursor)| (user_pk, Some(EventCursor::new(*cursor))));
    let mut stream = pubky
        .event_stream_for(&hs_pk)
        .add_users(users)?
        .limit(1)
        .path("/pub/")
        .subscribe()
        .await?;
    Ok(stream.next().await.transpose()?)
}
