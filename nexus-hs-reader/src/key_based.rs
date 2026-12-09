//! The key-based read of one homeserver: each of its users' `/events-stream` from where they stopped,
//! within a time budget, as the watcher has always read external homeservers.
//!
//! What the read needs to know of its users are three lookups, which the watcher answers from Neo4j and
//! Redis and the Nook from its users' saved indexes: who the homeserver serves ([`HomeserverUsers`]),
//! where each user resumes ([`UserCursors`]), and whether a user is still read there ([`ReadsHere`]).
//! What it does with each event is [`UserEvents`]. All four share the caller's error type, which says
//! what a failure stops ([`ReadError`]).

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use opentelemetry::metrics::Counter;
use opentelemetry::{global, KeyValue};
use pubky::{EventCursor, PublicKey};
use pubky_social_specs::PubkyId;
use tokio::sync::watch::Receiver;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use crate::homeserver::{HomeserverClient, HsError, HsStreamEvent, MAX_GROUPED_USERS};
use crate::{QuietBackoff, UserNotFoundBackoff, UserResumePoints, METER_NAME};

/// Counter for per-user stream events an External HS returned at or below the
/// ordering floor — a replay of already-indexed data, or a regression against an
/// earlier event in the same batch. The whole batch is rejected before any handler
/// runs. Labelled by `hs_id` only to avoid per-user metric cardinality.
static OUT_OF_ORDER_CURSOR_EXTERNAL_HS: LazyLock<Counter<u64>> = LazyLock::new(|| {
    global::meter(METER_NAME)
        .u64_counter("watcher.external_hs.cursor.out_of_order")
        .with_description("Per-user stream events a homeserver returned out of cursor order")
        .build()
});

/// How a run of an event processor ended when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// The run ended without failing or spending its budget: it did the work it found, or
    /// stopped early for shutdown.
    Completed,
    /// The run stopped at its budget with work left, keeping the cursors it reached. Not an
    /// event failure: nothing is retried. See [`KeyBasedReader::budget`].
    BudgetSpent,
}

/// The caller's error, and what a failure stops.
pub trait ReadError: From<HsError> + std::fmt::Debug + Send + Sync + 'static {
    /// Whether the failure stops the homeserver's run, as a homeserver or database that is down.
    fn should_not_retry_now(&self) -> bool;
    /// Whether the failure is the user's stream answering 404, which backs the user off.
    fn is_not_found(&self) -> bool;
    /// The homeserver returned an event at or below `cursor_floor`.
    fn cursor_out_of_order(hs_id: &str, user_id: &str, cursor: u64, cursor_floor: u64) -> Self;
    /// The homeserver returned, on `expected_user_id`'s stream, an event of `event_user_id`.
    fn user_id_mismatch(hs_id: &str, expected_user_id: &str, event_user_id: String) -> Self;
}

/// Which users a homeserver serves. The watcher: the `HOSTED_BY` edges in Neo4j.
#[async_trait::async_trait]
pub trait HomeserverUsers<E>: Send + Sync {
    async fn users_on(&self, hs_id: &str) -> Result<Vec<String>, E>;
}

/// Where each user's read of a homeserver resumes. The watcher: `UserHsCursor` in Redis.
#[async_trait::async_trait]
pub trait UserCursors<E>: Send + Sync {
    /// Each user's cursor on `hs_id`, in the order given, 0 for a user never read there.
    async fn read(&self, user_ids: &[&str], hs_id: &str) -> Result<Vec<u64>, E>;
    async fn write(&self, user_id: &str, hs_id: &str, cursor: u64) -> Result<(), E>;
}

/// Whether a user is still read on a homeserver. The watcher: their `HOSTED_BY` edge in Neo4j.
///
/// A run lists its users when it starts and reaches each one later, so the answer may have
/// changed since. Events fetched from a homeserver the user is no longer read on are left alone,
/// cursor included: after a move they may be the wipe of what the user took along.
#[async_trait::async_trait]
pub trait ReadsHere<E>: Send + Sync {
    async fn reads_here(&self, user_id: &str, hs_id: &PubkyId) -> Result<bool, E>;
}

/// What the read does with each event of a user's stream, owner checked. `Ok` moves the user's
/// cursor past the event, an event skipped included; an error stops the user's batch there.
#[async_trait::async_trait]
pub trait UserEvents<E>: Send + Sync {
    async fn handle(&self, hs_id: &str, user_id: &str, event: &HsStreamEvent) -> Result<(), E>;
}

/// The key-based read of one homeserver.
pub struct KeyBasedReader<E> {
    /// The homeserver read. Its key must be a curve point: the caller checks it before a run.
    pub homeserver_id: PubkyId,
    /// Max events the homeserver will send before closing a user's stream.
    /// Bounds execution time per user, preventing timeout and starvation.
    pub limit: u16,
    pub client: Arc<dyn HomeserverClient>,
    pub users: Arc<dyn HomeserverUsers<E>>,
    pub cursors: Arc<dyn UserCursors<E>>,
    pub reads_here: Arc<dyn ReadsHere<E>>,
    pub events: Arc<dyn UserEvents<E>>,
    pub user_not_found_backoff: Arc<UserNotFoundBackoff>,
    /// Where this homeserver's runs start, so a run that stops at its budget leaves the next
    /// run the users it did not reach
    pub user_resume_points: Arc<UserResumePoints>,
    pub shutdown_rx: Receiver<bool>,
    /// How long a run may spend on this homeserver. Once spent, the run stops after the event in
    /// progress, keeps the cursors it reached, starts no other user, and ends with
    /// [`RunOutcome::BudgetSpent`].
    pub budget: Duration,
    /// Read up to [`MAX_GROUPED_USERS`] users per request instead of one: `limit` then caps the
    /// whole request. The watcher reads one user per request.
    pub grouped: bool,
    /// Skips users whose reads keep bringing nothing for more and more runs; `None` reads every
    /// user every run, as the watcher does.
    pub quiet: Option<Arc<QuietBackoff>>,
    /// Reads only events under these paths (a trailing slash for a directory, else one file), so
    /// the homeserver sends none the caller would drop; `None` reads everything under `/pub/`, as
    /// the watcher does.
    pub paths: Option<&'static [&'static str]>,
}

impl<E: ReadError> KeyBasedReader<E> {
    /// One run over the homeserver's users, from where the last run stopped.
    pub async fn run(&self) -> Result<RunOutcome, E> {
        let hs_id = self.homeserver_id.to_string();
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

        if self.grouped {
            return self.run_grouped(&hs_id, &users, deadline).await;
        }

        for (index, (user_pk, cursor)) in users.iter().enumerate() {
            if *self.shutdown_rx.borrow() {
                debug!("Shutdown detected; stopping user iteration");
                return Ok(RunOutcome::Completed);
            }
            if self.skips(user_pk).await {
                continue;
            }

            let result = self.process_user(user_pk, *cursor, deadline).await;
            self.settle(user_pk, result).await?;

            // Checked after a user, not before, so a run makes progress even when finding its
            // users spent the budget. A batch the budget cut short also ends here.
            if self.budget_spent(&hs_id, &users, index, deadline).await {
                return Ok(RunOutcome::BudgetSpent);
            }
        }

        self.user_resume_points.record_full_pass(&hs_id).await;
        Ok(RunOutcome::Completed)
    }

    /// [`KeyBasedReader::run`] reading up to [`MAX_GROUPED_USERS`] users per request.
    async fn run_grouped(
        &self,
        hs_id: &str,
        users: &[(PublicKey, EventCursor)],
        deadline: Instant,
    ) -> Result<RunOutcome, E> {
        let mut due = Vec::with_capacity(users.len());
        for (index, (user_pk, cursor)) in users.iter().enumerate() {
            if !self.skips(user_pk).await {
                due.push((index, user_pk, *cursor));
            }
        }

        for chunk in due.chunks(MAX_GROUPED_USERS) {
            if *self.shutdown_rx.borrow() {
                debug!("Shutdown detected; stopping user iteration");
                return Ok(RunOutcome::Completed);
            }
            let asked: Vec<(PublicKey, u64)> = chunk
                .iter()
                .map(|(_, user_pk, cursor)| ((*user_pk).clone(), cursor.id()))
                .collect();
            let last = chunk.last().map_or(0, |(index, _, _)| *index);
            let read = match self.paths {
                None => {
                    self.client
                        .user_events_grouped(&self.homeserver_id, &asked, self.limit)
                        .await
                }
                Some(paths) => {
                    let asked: Vec<(PublicKey, Option<u64>)> = asked
                        .into_iter()
                        .map(|(user, cursor)| (user, Some(cursor)))
                        .collect();
                    self.client
                        .events_under(&self.homeserver_id, &asked, paths, self.limit, false)
                        .await
                }
            };
            let read = match read {
                Ok(read) => read,
                Err(error) => {
                    let err = E::from(error);
                    if err.should_not_retry_now() {
                        error!(
                            action = "abort_hs",
                            ?err,
                            "Grouped read failed; aborting homeserver run"
                        );
                        return Err(err);
                    }
                    error!(
                        action = "skip_users",
                        ?err,
                        "Grouped read failed; continuing with the next users"
                    );
                    if self.budget_spent(hs_id, users, last, deadline).await {
                        return Ok(RunOutcome::BudgetSpent);
                    }
                    continue;
                }
            };
            // A response cut at `limit` proves nothing of a user it brought no events of: theirs may come after the
            // last cursor returned.
            let exhausted = !read.full;
            for ((_, user_pk, cursor), (_, events)) in chunk.iter().zip(read.users) {
                let result = match events {
                    Ok(events) => {
                        self.process_fetched(user_pk, *cursor, events, exhausted, deadline)
                            .await
                    }
                    Err(error) => Err(E::from(error)),
                };
                self.settle(user_pk, result).await?;
            }

            if self.budget_spent(hs_id, users, last, deadline).await {
                return Ok(RunOutcome::BudgetSpent);
            }
        }

        self.user_resume_points.record_full_pass(hs_id).await;
        Ok(RunOutcome::Completed)
    }

    /// Whether the user sits this run out: a 404 backoff, or a quiet one.
    async fn skips(&self, user_pk: &PublicKey) -> bool {
        // Users whose event fetch previously returned 404 are skipped for an
        // increasing number of runs (see `UserNotFoundBackoff`).
        if self.user_not_found_backoff.consume_skip(user_pk).await {
            debug!(
                user_id = %user_pk.z32(), action = "skip_user",
                "Skipping user due to prior 404 (NotFound404) backoff",
            );
            return true;
        }
        match &self.quiet {
            Some(quiet) => quiet.consume_skip(user_pk).await,
            None => false,
        }
    }

    /// Settles one user's read: backs them off on a 404, and stops the run on a failure that
    /// should not be retried now.
    async fn settle(&self, user_pk: &PublicKey, result: Result<(), E>) -> Result<(), E> {
        let user_id = user_pk.z32();
        match result {
            Ok(()) => self.user_not_found_backoff.record_success(user_pk).await,
            Err(err) => {
                if err.should_not_retry_now() {
                    error!(
                        %user_id, action = "abort_hs", ?err,
                        "Got should-not-retry-now error while processing user; aborting homeserver run",
                    );
                    return Err(err);
                }

                if err.is_not_found() {
                    self.user_not_found_backoff.record_failure(user_pk).await;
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
        Ok(())
    }

    /// Whether the run's budget is spent after the user at `index`; if so, the next run starts
    /// from the user after it.
    async fn budget_spent(
        &self,
        hs_id: &str,
        users: &[(PublicKey, EventCursor)],
        index: usize,
        deadline: Instant,
    ) -> bool {
        if Instant::now() < deadline {
            return false;
        }
        info!(
            action = "stop_hs",
            budget_secs = self.budget.as_secs(),
            users_left = users.len() - index - 1,
            "Run budget spent; the next run starts from the next user",
        );
        self.user_resume_points
            .record_stop_after(hs_id, users, index)
            .await;
        true
    }

    /// Resolves the homeserver's users and reads where each resumes.
    #[tracing::instrument(name = "dx.users.resolve", skip_all)]
    async fn resolve_users_with_cursors(&self) -> Result<Vec<(PublicKey, EventCursor)>, E> {
        let hs_id: &str = self.homeserver_id.as_ref();
        let user_ids = self.users.users_on(hs_id).await?;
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
        let cursors = self.cursors.read(&user_id_strs, hs_id).await?;

        let users = valid_users
            .into_iter()
            .zip(cursors)
            .map(|((pk, _), cursor)| (pk, EventCursor::new(cursor)))
            .collect();

        Ok(users)
    }

    /// Fetches one user's events from their cursor and processes them.
    ///
    /// Each user gets their own `limit` budget, ensuring fair progress regardless
    /// of how many events other users have produced.
    #[tracing::instrument(name = "dx.user_events.process", skip_all, fields(user_id = %user_pk.z32()))]
    async fn process_user(
        &self,
        user_pk: &PublicKey,
        cursor: EventCursor,
        deadline: Instant,
    ) -> Result<(), E> {
        let stream_events = match self.paths {
            None => {
                self.client
                    .user_events(&self.homeserver_id, user_pk, cursor.id(), self.limit)
                    .await?
            }
            Some(paths) => {
                let asked = [(user_pk.clone(), Some(cursor.id()))];
                let read = self
                    .client
                    .events_under(&self.homeserver_id, &asked, paths, self.limit, false)
                    .await?;
                match read.users.into_iter().next() {
                    Some((_, events)) => events?,
                    None => Vec::new(),
                }
            }
        };
        self.process_fetched(user_pk, cursor, stream_events, true, deadline)
            .await
    }

    /// Processes one user's fetched events from their cursor.
    ///
    /// `exhausted` says an empty read means the user has nothing new: false when the request was cut at its limit
    /// before reaching them, which leaves their quiet backoff as it was.
    async fn process_fetched(
        &self,
        user_pk: &PublicKey,
        cursor: EventCursor,
        stream_events: Vec<HsStreamEvent>,
        exhausted: bool,
        deadline: Instant,
    ) -> Result<(), E> {
        let hs_id: &str = self.homeserver_id.as_ref();
        let user_id = user_pk.z32();
        if let Some(quiet) = &self.quiet {
            if stream_events.is_empty() {
                if exhausted {
                    quiet.record_empty(user_pk).await;
                }
            } else {
                quiet.record_active(user_pk).await;
            }
        }
        if stream_events.is_empty() {
            return Ok(());
        }

        if !self
            .reads_here
            .reads_here(&user_id, &self.homeserver_id)
            .await?
        {
            // The lookup logs why: only it knows where the user is read now.
            debug!(
                %user_id, action = "skip_user",
                "User is no longer read on this homeserver; leaving the fetched events unread",
            );
            return Ok(());
        }

        let (latest_cursor, result) = self
            .process_user_events(hs_id, &user_id, cursor.id(), stream_events, deadline)
            .await;

        if let Some(cursor_val) = latest_cursor {
            if let Err(write_err) = self.cursors.write(&user_id, hs_id, cursor_val).await {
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
    /// below what we have already indexed are rejected. The complete batch is
    /// validated before any handler runs.
    ///
    /// Returns the latest cursor that is safe to persist, plus the processing
    /// result. Cursor advancement is intentionally skipped for a user id mismatch
    /// and handler errors so those events are fetched again on the next run.
    async fn process_user_events(
        &self,
        hs_id: &str,
        user_id: &str,
        persisted_cursor: u64,
        stream_events: Vec<HsStreamEvent>,
        deadline: Instant,
    ) -> (Option<u64>, Result<(), E>) {
        if *self.shutdown_rx.borrow() {
            debug!(%user_id, "Shutdown detected; exiting event loop");
            return (None, Ok(()));
        }

        let mut cursor_floor = persisted_cursor;
        for stream_event in &stream_events {
            let cursor_id = stream_event.cursor;
            if cursor_id <= cursor_floor {
                OUT_OF_ORDER_CURSOR_EXTERNAL_HS
                    .add(1, &[KeyValue::new("hs_id", hs_id.to_string())]);
                return (
                    None,
                    Err(E::cursor_out_of_order(
                        hs_id,
                        user_id,
                        cursor_id,
                        cursor_floor,
                    )),
                );
            }
            cursor_floor = cursor_id;
        }

        let mut latest_cursor: Option<u64> = None;

        for stream_event in stream_events {
            if *self.shutdown_rx.borrow() {
                debug!(%user_id, "Shutdown detected; exiting event loop");
                break;
            }

            let cursor_id = stream_event.cursor;

            // External homeservers must not index another user's URI. Checked on the raw
            // resource, before the handler parses it, because a foreign user's path the handler
            // does not support would be skipped, and the cursor still advanced past it.
            let event_user_id = stream_event.owner().z32();
            if event_user_id != user_id {
                return (
                    latest_cursor,
                    Err(E::user_id_mismatch(hs_id, user_id, event_user_id)),
                );
            }

            if let Err(err) = self.events.handle(hs_id, user_id, &stream_event).await {
                return (latest_cursor, Err(err));
            }

            // Advance after successful handling, unsupported resources, or
            // logged parse errors. A user id mismatch and handler errors return
            // before this point, so their cursor is not persisted.
            latest_cursor = Some(cursor_id);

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
