use std::any::Any;
use std::collections::HashSet;
use std::fmt::{Debug, Display};
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{select, Either};
use futures::FutureExt;
use pubky::{EventCursor, PublicKey};
use tokio::sync::watch::{self, Receiver};
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use super::{
    run_consumer, shutdown_signalled, validate_limit, ConfigError, Missing, WatcherError,
    DEFAULT_EVENTS_LIMIT,
};
use crate::protocol::{check_stream_cursors, check_stream_limit, check_stream_user_pubkey};
use crate::run::{Run, RunOutcome};
#[cfg(doc)]
use crate::HsErrorKind;
use crate::{EventHandler, HsError, ProtocolViolation, StreamEvent, StreamReader};

/// The path an Event stream is read under when the builder sets none: everything its User
/// pubkey publishes.
/// Set another with [`StreamConsumerBuilder::path`].
pub const DEFAULT_STREAM_PATH: &str = "/pub/";

/// Builds a [`StreamConsumer`]: see [`Watcher::stream`](super::Watcher::stream). It sets the
/// Handler ([`Self::handler`]), the events limit ([`Self::events_limit`]), the path
/// ([`Self::path`]), the Budget ([`Self::budget`]) and the shutdown signal
/// ([`Self::shutdown`]); the User pubkeys are given to each [`StreamConsumer::run`].
#[must_use = "a builder does nothing until `build` is called"]
pub struct StreamConsumerBuilder<H> {
    hs_pubkey: PublicKey,
    handler: H,
    events_limit: u16,
    path: String,
    budget: Option<Duration>,
    reader: Arc<dyn StreamReader>,
    shutdown_rx: Receiver<bool>,
}

impl<H> Debug for StreamConsumerBuilder<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamConsumerBuilder")
            .field("hs_pubkey", &self.hs_pubkey)
            .field("events_limit", &self.events_limit)
            .field("path", &self.path)
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

impl StreamConsumerBuilder<Missing> {
    pub(super) fn new<C>(client: C, hs_pubkey: PublicKey) -> Self
    where
        C: StreamReader,
    {
        Self {
            hs_pubkey,
            handler: Missing,
            events_limit: DEFAULT_EVENTS_LIMIT,
            path: DEFAULT_STREAM_PATH.to_string(),
            budget: None,
            reader: Arc::new(client),
            shutdown_rx: watch::channel(false).1,
        }
    }
}

impl<H> StreamConsumerBuilder<H> {
    /// The most Events a Run asks for per User pubkey ([`DEFAULT_EVENTS_LIMIT`] by default).
    /// Zero is rejected by [`Self::build`].
    pub fn events_limit(mut self, limit: u16) -> Self {
        self.events_limit = limit;
        self
    }

    /// Reads only the Events whose Resource path starts with `path`
    /// ([`DEFAULT_STREAM_PATH`] by default). A path that does not start with `/` is
    /// rejected by [`Self::build`].
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    /// The Budget of each Run: how long it may go on reading users. Without one, a Run reads
    /// every user it is given.
    ///
    /// The Budget is looked at after each user, so a Run always reads at least one user,
    /// never cuts a user's Batch short, and can go past its Budget by one user's Read and
    /// Batch. When it has run out and users are left, the Run stops at the user just read,
    /// with [`StopReason::BudgetSpent`]; give the next Run [`StreamOutcome::next_users`], or
    /// the users past the Budget's reach are never read.
    pub fn budget(mut self, budget: Duration) -> Self {
        self.budget = Some(budget);
        self
    }

    /// The Handler each Event goes to: an [`EventHandler`] of [`StreamEvent`]s. Its error
    /// ends that User pubkey's Batch, and the Run gives it back as [`WatcherError::Handler`]
    /// in [`StreamOutcome::failures`]. Its panic stops the Run: see [`StopReason::Panicked`].
    pub fn handler<NewH>(self, handler: NewH) -> StreamConsumerBuilder<NewH> {
        StreamConsumerBuilder {
            hs_pubkey: self.hs_pubkey,
            handler,
            events_limit: self.events_limit,
            path: self.path,
            budget: self.budget,
            reader: self.reader,
            shutdown_rx: self.shutdown_rx,
        }
    }

    /// The shutdown signal: once `shutdown_rx` turns `true`, a Run stops with
    /// [`StopReason::Shutdown`]: before the next user, before the next Event, or during a
    /// Read, which is dropped. A Handler call is never cut short. A signal whose sender is
    /// dropped while it is `false` never stops a Run. Without it, a Run never stops for
    /// shutdown.
    pub fn shutdown(mut self, shutdown_rx: Receiver<bool>) -> Self {
        self.shutdown_rx = shutdown_rx;
        self
    }
}

impl<H> StreamConsumerBuilder<H> {
    /// Builds the Stream consumer. Fails on an events limit of zero, or a path that does not
    /// start with `/`. The error is a [`ConfigError`].
    pub fn build<Err>(self) -> Result<StreamConsumer<Err>, ConfigError>
    where
        H: EventHandler<StreamEvent, Err> + 'static,
        Err: Display + Debug + Send + Sync + 'static,
    {
        validate_limit(self.events_limit)?;
        if !self.path.starts_with('/') {
            return Err(ConfigError::InvalidPath { path: self.path });
        }

        Ok(StreamConsumer {
            config: Arc::new(Config {
                hs_pubkey_z32: self.hs_pubkey.z32(),
                hs_pubkey: self.hs_pubkey,
                handler: Arc::new(self.handler),
                events_limit: self.events_limit,
                path: self.path,
                budget: self.budget,
                reader: self.reader,
                shutdown_rx: self.shutdown_rx,
            }),
        })
    }
}

struct Config<Err> {
    hs_pubkey: PublicKey,
    hs_pubkey_z32: String,
    handler: Arc<dyn EventHandler<StreamEvent, Err>>,
    events_limit: u16,
    path: String,
    budget: Option<Duration>,
    reader: Arc<dyn StreamReader>,
    shutdown_rx: Receiver<bool>,
}

impl<Err> Config<Err> {
    fn check_shutdown(&self) -> Result<(), BatchEnd<Err>> {
        if *self.shutdown_rx.borrow() {
            return Err(BatchEnd::Stopped(StopReason::Shutdown));
        }
        Ok(())
    }

    fn budget_spent(&self, started: Instant) -> bool {
        self.budget
            .is_some_and(|budget| started.elapsed() >= budget)
    }
}

/// How a Run of a [`StreamConsumer`] ended. [`StreamConsumer::run`] returns it whatever went
/// wrong with a user, with the Homeserver or in the Handler, so the Checkpoints are not lost:
/// what went wrong is in [`Self::failures`] and [`Self::stopped`]. Only a Run that fails
/// loses them, as [`StreamConsumer::run`] says under "Errors". `Err` is the Handler's error.
///
/// Bind it and store its Checkpoints, as the example on
/// [`Watcher::stream`](super::Watcher::stream) does. An Outcome left unused is a warning, as
/// its Checkpoints are lost with it. With the warning denied, this does not compile:
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// # use pubky::{EventCursor, PublicKey};
/// # use pubky_watcher::{StreamConsumer, WatcherError};
/// # async fn example(
/// #     consumer: StreamConsumer<String>,
/// #     users: Vec<(PublicKey, EventCursor)>,
/// # ) -> Result<(), WatcherError<String>> {
/// consumer.run(users).await?;
/// # Ok(())
/// # }
/// ```
///
/// # Which failure belongs to whom
///
/// A failure that belongs to one user ends that user's Batch, and the next user is read. One
/// that belongs to the Homeserver stops the Run at that user, as does a Handler panic. The
/// Indexer's own limits, a spent Budget and the shutdown signal, stop the Run too, and are
/// not failures.
///
/// | What happened | Belongs to | The Run | Where it is | That user's Checkpoint |
/// |---|---|---|---|---|
/// | The Homeserver refused the user's Read ([`HsError::homeserver_unavailable`] is `false`) | the user | ends their Batch | [`Self::failures`], as [`WatcherError::Homeserver`] | the Cursor they were given |
/// | The Handler failed on one of the user's Events | the user | ends their Batch | [`Self::failures`], as [`WatcherError::Handler`] | the last Event handled |
/// | The Handler panicked on one of the user's Events | the Indexer | stops | [`Self::stopped`], as [`StopReason::Panicked`] | the last Event handled |
/// | The Homeserver is unavailable ([`HsError::homeserver_unavailable`] is `true`) | the Homeserver | stops | [`Self::stopped`], as [`StopReason::Homeserver`] | the Cursor they were given |
/// | A Protocol violation, of any kind | the Homeserver | stops | [`Self::stopped`], as [`StopReason::Protocol`] | the Cursor they were given |
/// | The Run's Budget ran out after the user, and users were left | the Indexer | stops | [`Self::stopped`], as [`StopReason::BudgetSpent`] | after their Batch; if it ended early, as the row of the failure that ended it says |
/// | The shutdown signal | the Indexer | stops | [`Self::stopped`], as [`StopReason::Shutdown`] | the last Event handled; the Cursor they were given if their Read was dropped |
#[derive(Debug)]
#[non_exhaustive]
#[must_use = "the Outcome holds one Checkpoint per User pubkey to store: the next Run starts from them"]
pub struct StreamOutcome<Err> {
    /// One Checkpoint per User pubkey the Run was given, in the order given: the Cursor with
    /// every Event of that User pubkey before it handled. They are the ones an Indexer may
    /// store, and the next Run is given [`Self::next_users`].
    ///
    /// A Checkpoint moves after each Event the Handler handled, and never past an Event it
    /// did not handle, as [`EventHandler::handle`] says under "A Consumer never skips an
    /// Event". Where each failure and each stop leaves that user's Checkpoint is the last
    /// column of ["Which failure belongs to whom"](Self#which-failure-belongs-to-whom). A
    /// user who was not read because the Run stopped before them keeps the Cursor they were
    /// given.
    ///
    /// The one thing a Checkpoint moves past unhandled is a stream event the SDK cannot read
    /// (no valid path or Cursor line, a type other than `PUT` or `DEL`, a `PUT` without a valid
    /// content hash): the SDK drops it before the Consumer sees it, and logs it at `error`
    /// ("Failed to parse SSE event, skipping"). The Checkpoint moves past it with the next
    /// Event of that user's Batch. A Batch made only of such events holds no Event, so that
    /// user's Checkpoint stays: they are in neither [`Self::failures`] nor [`Self::stopped`],
    /// and look caught up on every Run.
    pub checkpoints: Vec<(PublicKey, EventCursor)>,
    /// Each User pubkey whose Batch ended early while the Run went on to the next user, with
    /// the error that ended it, in the order read: the failures that belong to the user in
    /// ["Which failure belongs to whom"](Self#which-failure-belongs-to-whom). Only two
    /// variants of [`WatcherError`] appear here: [`WatcherError::Homeserver`], with an
    /// [`HsErrorKind`] of `NotFound`, `Rejected` (every status, `408` included), `TooLarge`,
    /// `Malformed` or `Sdk`, and [`WatcherError::Handler`], with the Handler's own error.
    ///
    /// The failure that stops a Run is in [`Self::stopped`] only, never here. A spent Budget
    /// is not a failure: the user it stops the Run at ([`StopReason::BudgetSpent`]) is also
    /// listed here when their Batch ended early.
    ///
    /// It holds at most one entry per user given, as a Batch ends early once.
    pub failures: Vec<(PublicKey, WatcherError<Err>)>,
    /// The Events the Handler handled, each through [`EventHandler::handle`]. It counts those
    /// of a user listed in [`Self::failures`] too: the ones handled before their Batch ended.
    pub handled_events: usize,
    /// The Run's Stop reason: the User pubkey it stopped at and the [`StopReason`], the same
    /// pair as in [`Self::failures`]. `None` when the Run read every user, and for a Run given
    /// no users.
    ///
    /// The users after the one named were not read, and every Checkpoint in
    /// [`Self::checkpoints`] may still be stored.
    pub stopped: Option<(PublicKey, StopReason)>,
}

impl<Err> StreamOutcome<Err> {
    /// The users to give the next [`StreamConsumer::run`]: [`Self::checkpoints`], with the user
    /// [`Self::stopped`] names moved last, whatever the [`StopReason`]. Users A, B and C,
    /// where the Run stopped at B, are next read as C, A, B.
    ///
    /// It skips no user and moves no Checkpoint. Without it, a user whose Read stops every
    /// Run, or a Budget that runs out at the same user every Run, keeps the users after them
    /// from ever being read.
    pub fn next_users(&self) -> Vec<(PublicKey, EventCursor)> {
        let mut users = self.checkpoints.clone();
        if let Some((stopped_at, _)) = &self.stopped {
            if let Some(i) = users.iter().position(|(user, _)| user == stopped_at) {
                users.rotate_left(i + 1);
            }
        }
        users
    }
}

/// Why a Run of a [`StreamConsumer`] stopped before reading every User pubkey's Event
/// stream, next to the user it stopped at in [`StreamOutcome::stopped`]. A stopped Run has
/// not failed: it returned `Ok`, with every Checkpoint in [`StreamOutcome::checkpoints`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum StopReason {
    /// The shutdown signal ([`StreamConsumerBuilder::shutdown`]) turned `true`. It is the
    /// Indexer's own stop, and says nothing about the Homeserver.
    Shutdown,
    /// The Homeserver could not be read, with the [`HsError`] of the Read that failed. Its
    /// [`HsErrorKind`] is `Timeout`, `Transport`, `ServerError` or `RateLimited`. Any other
    /// kind ends one user's Batch and is listed in [`StreamOutcome::failures`].
    ///
    /// The Run does not go on to the next user: each of these kinds says the Homeserver
    /// itself is unavailable ([`HsError::homeserver_unavailable`]), and each further user
    /// would send it one more Read.
    Homeserver(HsError),
    /// The Homeserver's answer was a Protocol violation, as the [`ProtocolViolation`] says:
    /// none of its Events is handled, and the Run reads nothing more from that Homeserver.
    /// It names the User pubkey whose Event stream broke the rules, the one
    /// [`StreamOutcome::stopped`] names too.
    Protocol(ProtocolViolation),
    /// The Handler panicked on an Event of the User pubkey [`StreamOutcome::stopped`] names,
    /// while it made its future or while that future was polled. That user's Checkpoint is
    /// the last Event handled before it, so the next Run hands the Event that panicked to the
    /// Handler again. The Run does not go on to the next user: a Handler that panicked may be
    /// left broken, by a poisoned lock or a half-done write. The panic is logged at `error`,
    /// with the Event's Cursor and at most the first 256 bytes of its message.
    ///
    /// Only a panic that unwinds is caught: in a build with `panic = "abort"`, a Handler
    /// panic ends the process, and the Run returns nothing.
    Panicked,
    /// The Run's Budget ([`StreamConsumerBuilder::budget`]) ran out, and
    /// [`StreamOutcome::stopped`] names the user read last. That user's Checkpoint is after
    /// every Event of their Batch the Handler handled, and the users after them were not
    /// read. It is the Indexer's own limit, and says nothing about the Homeserver.
    BudgetSpent,
}

/// A Stream consumer: a Consumer that reads the Event streams of chosen User pubkeys on one
/// Homeserver, one after the other, one Batch each per [`Self::run`]. It is built once, by
/// [`Watcher::stream`](super::Watcher::stream), and makes any number of Runs: each
/// [`Self::run`] is given the User pubkeys to read. `Err` is its Handler's error.
pub struct StreamConsumer<Err> {
    config: Arc<Config<Err>>,
}

impl<Err> Debug for StreamConsumer<Err> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamConsumer")
            .field("hs_pubkey", &self.config.hs_pubkey)
            .field("events_limit", &self.config.events_limit)
            .field("path", &self.config.path)
            .field("budget", &self.config.budget)
            .finish_non_exhaustive()
    }
}

impl<Err> StreamConsumer<Err>
where
    Err: Display + Debug + Send + Sync + 'static,
{
    /// Makes one Run over `users`, pairs of a User pubkey and the Cursor to read it from:
    /// reads each User pubkey's Events after its Cursor, hands them to the Handler in order,
    /// and returns each one's Checkpoint in [`StreamOutcome::checkpoints`], in the order of
    /// `users`. Give the next Run [`StreamOutcome::next_users`], or the new list when the
    /// Indexer's users changed.
    ///
    /// The Run returns `Ok` with every Checkpoint whatever went wrong with a user, with the
    /// Homeserver or in the Handler, so a plain `?` keeps them; only a Run that fails loses
    /// them (see "Errors"). What went wrong is in the [`StreamOutcome`]: what ended one user's
    /// Batch in [`StreamOutcome::failures`], and what stopped the Run, with the user it
    /// stopped at, in [`StreamOutcome::stopped`].
    /// ["Which failure belongs to whom"](StreamOutcome#which-failure-belongs-to-whom) says
    /// which is which, and where each leaves that user's Checkpoint.
    ///
    /// An Event stream's Batch is checked whole before any of its Events is handled, by the
    /// Protocol checks in this order: [`check_stream_limit`] (no more Events than asked for),
    /// [`check_stream_cursors`] (Cursors that advance), then
    /// [`check_stream_user_pubkey`] on every Event (each its own User pubkey's). The first
    /// Protocol violation found ([`ProtocolViolation`]) is the one reported: none of the
    /// Batch's Events is handled, and the Run reads nothing more from that Homeserver.
    ///
    /// A Run with no users is a normal Run: it returns `Ok` with nothing read, nothing
    /// handled and no [`StreamOutcome::stopped`].
    ///
    /// The loop that catches up, one Run after the other, and when to back off a Homeserver
    /// that stopped a Run, are in the crate's `stream_consumer` example
    /// (`examples/stream_consumer.rs`).
    ///
    /// # Errors
    ///
    /// The Run fails only when it could not be made, or panicked outside the Handler:
    ///
    /// - [`WatcherError::DuplicateUser`]: a User pubkey listed twice, rejected before any
    ///   Read, so nothing was read and nothing handled.
    /// - [`WatcherError::Panicked`]: a panic outside the Handler, such as in the
    ///   [`StreamReader`] or in the crate itself. It can come after earlier users' Events were
    ///   handled, and loses every Checkpoint of the Run: the next Run starts from the Cursors
    ///   in the Indexer's Cursor store, and hands those Events to the Handler again.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future aborts the Run's task, and its Checkpoints are lost: see
    /// [`run_on_own_task`](crate::run::run_on_own_task#cancel-safety). To end a Run and keep its
    /// Checkpoints, use the shutdown signal ([`StreamConsumerBuilder::shutdown`]).
    ///
    /// # Panics
    ///
    /// Outside a Tokio runtime with its time driver: see
    /// [`run_on_own_task`](crate::run::run_on_own_task#panics).
    pub async fn run(
        &self,
        users: Vec<(PublicKey, EventCursor)>,
    ) -> Result<StreamOutcome<Err>, WatcherError<Err>> {
        let run = Arc::new(StreamRun {
            config: self.config.clone(),
            users,
        });
        let read_run = run.clone();
        run_consumer(run.instance_name(), &run.config.hs_pubkey, async move {
            read_run.read().await
        })
        .await
    }
}

/// One Run of a [`StreamConsumer`], as a [`Run`], so each Event is handled in its
/// [`Run::event_span`].
struct StreamRun<Err> {
    config: Arc<Config<Err>>,
    users: Vec<(PublicKey, EventCursor)>,
}

/// Why the Handler did not handle an Event: the error of [`StreamRun`] as a [`Run`], which
/// the Event's span records.
#[derive(Debug, thiserror::Error)]
enum HandlerFailure<Err> {
    #[error("{0}")]
    Error(Err),
    /// The Handler panicked. The panic's message is logged where it was caught, not kept.
    #[error("the handler panicked")]
    Panicked,
}

#[async_trait::async_trait]
impl<Err> Run<StreamEvent, HandlerFailure<Err>> for StreamRun<Err>
where
    Err: Display + Debug + Send + Sync + 'static,
{
    fn instance_name(&self) -> &'static str {
        "StreamConsumer"
    }

    fn hs_pubkey(&self) -> &PublicKey {
        &self.config.hs_pubkey
    }

    async fn handle(&self, event: &StreamEvent) -> Result<(), HandlerFailure<Err>> {
        // Only the Handler's panic is caught, raised while it makes its future or while that
        // future is polled. The Run is unwind safe: it holds nothing the call can leave
        // half-changed, and stops without calling the Handler again. Whether a later Run may
        // reuse a Handler that panicked is the Indexer's call.
        let handled = AssertUnwindSafe(async {
            self.config
                .handler
                .handle(event, &self.config.hs_pubkey)
                .await
        })
        .catch_unwind()
        .await;
        match handled {
            Ok(result) => result.map_err(HandlerFailure::Error),
            Err(payload) => {
                // The Run's stop line, logged here in the Event's span, where the payload is.
                error!(
                    homeserver = %self.config.hs_pubkey_z32,
                    user = %event.user_pubkey().z32(),
                    cursor = event.cursor.id(),
                    panic = ?panic_message(&*payload),
                    "The handler panicked; the run stops"
                );
                Err(HandlerFailure::Panicked)
            }
        }
    }

    // Never called: `StreamConsumer::run` runs `read`.
    async fn run_internal(self: Arc<Self>) -> Result<RunOutcome, HandlerFailure<Err>> {
        Ok(RunOutcome::Completed)
    }
}

impl<Err> StreamRun<Err>
where
    Err: Display + Debug + Send + Sync + 'static,
{
    async fn read(&self) -> Result<StreamOutcome<Err>, WatcherError<Err>> {
        let started = Instant::now();
        if let Some(user_pubkey) = listed_twice(&self.users).cloned() {
            return Err(WatcherError::DuplicateUser { user_pubkey });
        }

        let hs_pubkey = &self.config.hs_pubkey_z32;
        let mut checkpoints = self.users.clone();
        let mut failures = Vec::new();
        let mut handled_events = 0;
        let mut stopped = None;

        for (index, (user_pubkey, checkpoint)) in checkpoints.iter_mut().enumerate() {
            let batch_stop = match self
                .read_user(user_pubkey, checkpoint, &mut handled_events)
                .await
            {
                Ok(()) => None,
                Err(BatchEnd::Failed(error)) => {
                    warn!(
                        homeserver = %hs_pubkey,
                        user = %user_pubkey.z32(),
                        %error,
                        "The user's batch ended early; reading the next user"
                    );
                    failures.push((user_pubkey.clone(), error));
                    None
                }
                Err(BatchEnd::Stopped(reason)) => Some(reason),
            };
            // The Budget is looked at after a user, not before, so that every Run reads at
            // least one user and no Batch is cut short.
            let users_left = index + 1 < self.users.len();
            let stop = batch_stop.or_else(|| {
                (users_left && self.config.budget_spent(started)).then_some(StopReason::BudgetSpent)
            });

            if let Some(reason) = stop {
                log_stop(hs_pubkey, user_pubkey, &reason);
                stopped = Some((user_pubkey.clone(), reason));
                break;
            }
        }

        Ok(StreamOutcome {
            checkpoints,
            failures,
            handled_events,
            stopped,
        })
    }

    /// Reads one Batch of `user_pubkey`'s Event stream after `checkpoint`, checks it whole,
    /// and hands its Events to the Handler, moving `checkpoint` and counting in
    /// `handled_events` after each Event handled, and only then.
    async fn read_user(
        &self,
        user_pubkey: &PublicKey,
        checkpoint: &mut EventCursor,
        handled_events: &mut usize,
    ) -> Result<(), BatchEnd<Err>> {
        let config = &self.config;
        config.check_shutdown()?;

        let cursor = *checkpoint;
        debug!(user = %user_pubkey.z32(), cursor = cursor.id(), "Reading the user's events");
        let read = config.reader.read_stream(
            &config.hs_pubkey,
            user_pubkey,
            cursor,
            config.events_limit,
            &config.path,
        );
        let events = match select(read, pin!(shutdown_signalled(&config.shutdown_rx))).await {
            Either::Left((read, _)) => read.map_err(sort_failed_read)?,
            Either::Right(_) => return Err(BatchEnd::Stopped(StopReason::Shutdown)),
        };
        let stopped = |violation| BatchEnd::Stopped(StopReason::Protocol(violation));
        check_stream_limit(user_pubkey, config.events_limit, &events).map_err(stopped)?;
        check_stream_cursors(user_pubkey, cursor, &events).map_err(stopped)?;
        for event in &events {
            check_stream_user_pubkey(user_pubkey, event).map_err(stopped)?;
        }

        for event in &events {
            config.check_shutdown()?;
            self.handle_event(event)
                .await
                .map_err(|failure| match failure {
                    HandlerFailure::Error(error) => BatchEnd::Failed(WatcherError::Handler(error)),
                    HandlerFailure::Panicked => BatchEnd::Stopped(StopReason::Panicked),
                })?;
            *checkpoint = event.cursor;
            *handled_events += 1;
        }

        Ok(())
    }
}

/// Why not every Event of one User pubkey's Batch was handled.
enum BatchEnd<Err> {
    /// The Batch ended early, and the Run goes on with the next User pubkey.
    Failed(WatcherError<Err>),
    /// The Run stops: no further User pubkey is read.
    Stopped(StopReason),
}

/// Sorts a failed Read of a User pubkey's Event stream by
/// [`HsError::homeserver_unavailable`]: an unavailable Homeserver stops the Run, and any
/// other failure is that user's and ends their Batch.
fn sort_failed_read<Err>(error: HsError) -> BatchEnd<Err> {
    if error.homeserver_unavailable() {
        BatchEnd::Stopped(StopReason::Homeserver(error))
    } else {
        BatchEnd::Failed(WatcherError::Homeserver(error))
    }
}

/// Logs that the Run on the Homeserver `hs_pubkey` stopped at `user_pubkey`, for `reason`,
/// except for a Handler panic, whose line [`StreamRun::handle`] logs.
fn log_stop(hs_pubkey: &str, user_pubkey: &PublicKey, reason: &StopReason) {
    let user = user_pubkey.z32();
    match reason {
        StopReason::Shutdown => debug!(
            homeserver = %hs_pubkey,
            %user,
            "Shutdown detected; the run stops"
        ),
        StopReason::Homeserver(error) => warn!(
            homeserver = %hs_pubkey,
            %user,
            %error,
            "The homeserver could not be read; the run stops"
        ),
        StopReason::Protocol(violation) => warn!(
            homeserver = %hs_pubkey,
            %user,
            error = %violation,
            "Protocol violation; the run stops"
        ),
        StopReason::Panicked => {}
        StopReason::BudgetSpent => info!(
            homeserver = %hs_pubkey,
            %user,
            "The run budget is spent; the run stops"
        ),
    }
}

/// How much of a Handler panic's message is logged: the message can hold any text an Event
/// led to, and has no cap of its own.
const MAX_PANIC_MESSAGE_BYTES: usize = 256;

/// The message of a caught panic's `payload`, cut to at most [`MAX_PANIC_MESSAGE_BYTES`] on
/// a char boundary. `panic!` gives a `&str` or a `String`; any other payload has no message.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("the panic carries no message");
    let mut end = message.len().min(MAX_PANIC_MESSAGE_BYTES);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message[..end].to_string()
}

/// The first User pubkey `users` lists a second time, if any: read from two Cursors, its
/// Events would be handled twice.
fn listed_twice(users: &[(PublicKey, EventCursor)]) -> Option<&PublicKey> {
    let mut seen = HashSet::with_capacity(users.len());
    users
        .iter()
        .map(|(user_pubkey, _)| user_pubkey)
        .find(|user_pubkey| !seen.insert(*user_pubkey))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::future::Future;
    use std::pin::{pin, Pin};
    use std::sync::Mutex;
    use std::time::Duration;

    use pubky::{EventCursor, PublicKey};
    use tokio::sync::{watch, Notify};

    use super::panic_message;
    use crate::fixtures::{event, key, leak, not_advanced};
    use crate::{
        ConfigError, EventHandler, FeedConsumer, HsError, HsErrorKind, HsOp, ProtocolViolation,
        StopReason, StreamConsumer, StreamEvent, StreamOutcome, StreamReader, Watcher,
        WatcherError,
    };

    /// What a scripted Read of a User pubkey's Event stream answers: a Batch, or why the
    /// Read failed.
    type Answer = Result<Vec<StreamEvent>, HsErrorKind>;

    /// Answers each Read of a User pubkey's Event stream with that user's next scripted
    /// answer, and with no Events once they are used up, recording the requests.
    #[derive(Default)]
    struct Streams {
        answers: Mutex<HashMap<PublicKey, VecDeque<Answer>>>,
        requests: Mutex<Vec<(PublicKey, u64, u16, String)>>,
    }

    impl Streams {
        /// One Batch per User pubkey.
        fn new(events: Vec<(&PublicKey, Vec<StreamEvent>)>) -> &'static Self {
            Self::in_turn(
                events
                    .into_iter()
                    .map(|(user, events)| (user, vec![events]))
                    .collect(),
            )
        }

        /// Each User pubkey's Batches, one per Read, in order.
        fn in_turn(batches: Vec<(&PublicKey, Vec<Vec<StreamEvent>>)>) -> &'static Self {
            Self::answering(
                batches
                    .into_iter()
                    .map(|(user, batches)| (user, batches.into_iter().map(Ok).collect()))
                    .collect(),
            )
        }

        /// Each User pubkey's answers, one per Read, in order: a Batch, or the kind of
        /// failure the Read ends with.
        fn answering(answers: Vec<(&PublicKey, Vec<Answer>)>) -> &'static Self {
            leak(Self {
                answers: Mutex::new(
                    answers
                        .into_iter()
                        .map(|(user, answers)| (user.clone(), answers.into()))
                        .collect(),
                ),
                requests: Mutex::default(),
            })
        }

        /// The Reads asked for so far: whose Event stream, and after which Cursor.
        fn reads(&self) -> Vec<(PublicKey, u64)> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|(user, cursor, _, _)| (user.clone(), *cursor))
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl StreamReader for &'static Streams {
        async fn read_stream(
            &self,
            hs_pubkey: &PublicKey,
            user_pubkey: &PublicKey,
            cursor: EventCursor,
            limit: u16,
            path: &str,
        ) -> Result<Vec<StreamEvent>, HsError> {
            self.requests.lock().unwrap().push((
                user_pubkey.clone(),
                cursor.id(),
                limit,
                path.to_string(),
            ));
            let mut answers = self.answers.lock().unwrap();
            answers
                .get_mut(user_pubkey)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| Ok(Vec::new()))
                .map_err(|kind| HsError::new(hs_pubkey, HsOp::ReadStream, kind))
        }
    }

    /// Records the Cursors of the Events it gets, or panics on the Event at `panic_at_cursor`.
    /// After recording the Event at `wait_at_cursor`, it notifies `waiting` and waits for
    /// `gate`.
    #[derive(Default)]
    struct Recorder {
        cursors: Mutex<Vec<u64>>,
        /// The Homeserver each recorded Event came with.
        homeservers: Mutex<Vec<PublicKey>>,
        panic_at_cursor: Option<u64>,
        wait_at_cursor: Option<u64>,
        waiting: Notify,
        gate: Notify,
    }

    #[async_trait::async_trait]
    impl EventHandler<StreamEvent, String> for &'static Recorder {
        async fn handle(&self, event: &StreamEvent, hs_pubkey: &PublicKey) -> Result<(), String> {
            let cursor = event.cursor.id();
            if self.panic_at_cursor == Some(cursor) {
                panic!("the handler panicked at cursor {cursor}");
            }
            self.cursors.lock().unwrap().push(cursor);
            self.homeservers.lock().unwrap().push(hs_pubkey.clone());
            if self.wait_at_cursor == Some(cursor) {
                self.waiting.notify_one();
                self.gate.notified().await;
            }
            Ok(())
        }
    }

    fn recorder() -> &'static Recorder {
        leak(Recorder::default())
    }

    /// Each User pubkey's Events are handled, and each moves to its own Checkpoint.
    #[tokio::test]
    async fn each_user_moves_to_their_own_checkpoint() {
        let (alice, bob, carol) = (key(), key(), key());
        let reader = Streams::new(vec![
            (&alice, vec![event(&alice, 11), event(&alice, 12)]),
            (&bob, vec![event(&bob, 31)]),
        ]);
        let handler = recorder();
        let users = vec![
            (alice.clone(), EventCursor::new(10)),
            (bob.clone(), EventCursor::new(30)),
            (carol.clone(), EventCursor::new(50)),
        ];
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let outcome = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(users)
            .await
            .unwrap();

        assert!(outcome.stopped.is_none());
        assert_eq!(outcome.handled_events, 3);
        assert_eq!(
            outcome.checkpoints,
            vec![
                (alice, EventCursor::new(12)),
                (bob, EventCursor::new(31)),
                (carol, EventCursor::new(50)),
            ]
        );
        assert_eq!(*handler.cursors.lock().unwrap(), [11, 12, 31]);
    }

    /// One Handler serves two Consumers, and each call names the Homeserver of the Consumer
    /// that made it: the one to read the Event's Resource from.
    #[tokio::test]
    async fn each_event_comes_with_the_homeserver_that_delivered_it() {
        let alice = key();
        let handler = recorder();
        let (first, second) = (key(), key());

        for hs in [&first, &second] {
            let reader = Streams::new(vec![(&alice, vec![event(&alice, 11)])]);
            let outcome = Watcher::stream(reader, hs.clone())
                .handler(handler)
                .build()
                .unwrap()
                .run(vec![(alice.clone(), EventCursor::new(10))])
                .await
                .unwrap();
            assert_eq!(outcome.handled_events, 1);
        }

        assert_eq!(*handler.homeservers.lock().unwrap(), [first, second]);
    }

    /// One Consumer makes any number of Runs: the Checkpoints of a Run that did not stop are
    /// the next Run's users as they are, and each user is read from where they stopped.
    #[tokio::test]
    async fn the_next_run_reads_each_user_from_the_last_checkpoints() {
        let (alice, bob, carol) = (key(), key(), key());
        let reader = Streams::in_turn(vec![
            (
                &alice,
                vec![
                    vec![event(&alice, 11), event(&alice, 12)],
                    vec![event(&alice, 13)],
                ],
            ),
            (&bob, vec![vec![event(&bob, 31)], vec![event(&bob, 32)]]),
        ]);
        let handler = recorder();
        let users = vec![
            (alice.clone(), EventCursor::new(10)),
            (bob.clone(), EventCursor::new(30)),
            (carol.clone(), EventCursor::new(50)),
        ];
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let consumer = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap();

        let first = consumer.run(users).await.unwrap();
        let second = consumer.run(first.checkpoints).await.unwrap();

        assert!(second.stopped.is_none());
        assert_eq!(second.handled_events, 2);
        assert_eq!(
            second.checkpoints,
            vec![
                (alice.clone(), EventCursor::new(13)),
                (bob.clone(), EventCursor::new(32)),
                (carol.clone(), EventCursor::new(50)),
            ]
        );
        assert_eq!(
            reader.reads(),
            [
                (alice.clone(), 10),
                (bob.clone(), 30),
                (carol.clone(), 50),
                (alice, 12),
                (bob, 31),
                (carol, 50),
            ]
        );
        assert_eq!(*handler.cursors.lock().unwrap(), [11, 12, 31, 13, 32]);
    }

    /// The next Run's users are the Checkpoints as they are when the Run did not stop, and
    /// rotated past the user it stopped at when it did, so that the users after that one are
    /// read first. A Run stopped at its last user keeps the order.
    #[test]
    fn the_next_users_start_after_the_user_the_run_stopped_at() {
        let (a, b, c) = (key(), key(), key());
        let checkpoints = vec![
            (a.clone(), EventCursor::new(15)),
            (b.clone(), EventCursor::new(20)),
            (c.clone(), EventCursor::new(30)),
        ];
        let outcome = |stopped: Option<&PublicKey>| StreamOutcome::<String> {
            checkpoints: checkpoints.clone(),
            failures: Vec::new(),
            handled_events: 0,
            stopped: stopped.map(|user| (user.clone(), StopReason::BudgetSpent)),
        };
        let order = |users: Vec<(PublicKey, EventCursor)>| {
            users
                .into_iter()
                .map(|(user, cursor)| (user, cursor.id()))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            order(outcome(None).next_users()),
            order(checkpoints.clone())
        );
        assert_eq!(
            order(outcome(Some(&b)).next_users()),
            vec![(c.clone(), 30), (a.clone(), 15), (b.clone(), 20)]
        );
        assert_eq!(
            order(outcome(Some(&c)).next_users()),
            order(checkpoints.clone())
        );
    }

    /// A Run with no users is a normal Run: nothing is read, nothing is handled, and it is
    /// not reported as stopped early.
    #[tokio::test]
    async fn a_run_with_no_users_reads_nothing() {
        let reader = Streams::new(vec![]);
        let handler = recorder();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let outcome = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(vec![])
            .await
            .unwrap();

        assert!(outcome.stopped.is_none());
        assert_eq!(outcome.handled_events, 0);
        assert!(outcome.checkpoints.is_empty());
        assert!(reader.reads().is_empty());
        assert!(handler.cursors.lock().unwrap().is_empty());
    }

    /// A User pubkey listed twice fails the Run before any Read, even of the users listed
    /// before it: its two Cursors would read the same Events twice.
    #[tokio::test]
    async fn a_user_listed_twice_fails_the_run_before_any_read() {
        let (alice, bob) = (key(), key());
        let reader = Streams::new(vec![
            (&alice, vec![event(&alice, 21)]),
            (&bob, vec![event(&bob, 31)]),
        ]);
        let handler = recorder();
        let users = vec![
            (bob, EventCursor::new(30)),
            (alice.clone(), EventCursor::new(10)),
            (alice.clone(), EventCursor::new(20)),
        ];
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let result = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(users)
            .await;

        assert!(
            matches!(&result, Err(WatcherError::DuplicateUser { user_pubkey }) if *user_pubkey == alice),
            "{result:?}"
        );
        assert!(reader.reads().is_empty());
        assert!(handler.cursors.lock().unwrap().is_empty());
    }

    /// Each request asks for the User pubkey's Cursor, the limit and the path: `/pub/` unless
    /// set.
    #[tokio::test]
    async fn requests_carry_the_cursor_limit_and_path() {
        let alice = key();
        for (path, expected) in [(None, "/pub/"), (Some("/pub/my.app/"), "/pub/my.app/")] {
            let reader = Streams::new(vec![]);
            let (_shutdown_tx, shutdown_rx) = watch::channel(false);
            let mut builder = Watcher::stream(reader, key())
                .handler(recorder())
                .events_limit(9);
            if let Some(path) = path {
                builder = builder.path(path);
            }

            let _ = builder
                .shutdown(shutdown_rx)
                .build()
                .unwrap()
                .run(vec![(alice.clone(), EventCursor::new(4))])
                .await
                .unwrap();

            assert_eq!(
                *reader.requests.lock().unwrap(),
                [(alice.clone(), 4, 9, expected.to_string())]
            );
        }
    }

    /// A Protocol violation stops the Run: a Batch with more Events than asked for, an Event
    /// of another User pubkey, or a Cursor that does not advance hands none of that
    /// answer's Events to the Handler. The stop reason names the User pubkey whose Event
    /// stream broke the rules and is not also listed under `failures`, later users are not
    /// read, and the earlier users keep the Checkpoints they reached.
    #[tokio::test]
    async fn a_protocol_violation_stops_the_run_and_hands_none_of_its_events_to_the_handler() {
        let (alice, bob, carol, mallory) = (key(), key(), key(), key());
        for (events, expected) in [
            (
                vec![event(&bob, 31), event(&bob, 32), event(&bob, 33)],
                ProtocolViolation::TooManyEvents {
                    user_pubkey: Some(bob.clone()),
                    got: 3,
                    limit: 2,
                },
            ),
            (
                vec![event(&bob, 31), event(&mallory, 32)],
                ProtocolViolation::UnexpectedUserPubkey {
                    user_pubkey: bob.clone(),
                    got: mallory.clone(),
                },
            ),
            (vec![event(&bob, 30)], not_advanced(Some(&bob), 30, 30)),
            (
                vec![event(&bob, 32), event(&bob, 31)],
                not_advanced(Some(&bob), 32, 31),
            ),
        ] {
            let reader = Streams::new(vec![
                (&alice, vec![event(&alice, 11), event(&alice, 12)]),
                (&bob, events),
                (&carol, vec![event(&carol, 51)]),
            ]);
            let handler = recorder();
            let users = vec![
                (alice.clone(), EventCursor::new(10)),
                (bob.clone(), EventCursor::new(30)),
                (carol.clone(), EventCursor::new(50)),
            ];
            let (_shutdown_tx, shutdown_rx) = watch::channel(false);

            let outcome = Watcher::stream(reader, key())
                .handler(handler)
                .events_limit(2)
                .shutdown(shutdown_rx)
                .build()
                .unwrap()
                .run(users)
                .await
                .unwrap();

            assert!(
                matches!(
                    &outcome.stopped,
                    Some((user, StopReason::Protocol(got))) if *user == bob && *got == expected
                ),
                "{:?}",
                outcome.stopped
            );
            assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
            assert_eq!(
                outcome.checkpoints,
                vec![
                    (alice.clone(), EventCursor::new(12)),
                    (bob.clone(), EventCursor::new(30)),
                    (carol.clone(), EventCursor::new(50)),
                ]
            );
            assert_eq!(outcome.handled_events, 2);
            assert_eq!(reader.reads(), [(alice.clone(), 10), (bob.clone(), 30)]);
            assert_eq!(*handler.cursors.lock().unwrap(), [11, 12]);
        }
    }

    /// A Batch that breaks two rules reports the one checked first: its Cursors are checked
    /// before whose Events they are, so an Event of another User pubkey followed by an
    /// out-of-order Cursor stops the Run on the Cursor. None of the Batch is handled.
    #[tokio::test]
    async fn an_unexpected_user_pubkey_and_an_out_of_order_cursor_stop_on_the_cursor() {
        let (bob, carol, mallory) = (key(), key(), key());
        let reader = Streams::new(vec![
            (&bob, vec![event(&mallory, 31), event(&bob, 30)]),
            (&carol, vec![event(&carol, 51)]),
        ]);
        let handler = recorder();
        let users = vec![
            (bob.clone(), EventCursor::new(30)),
            (carol.clone(), EventCursor::new(50)),
        ];
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let outcome = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(users.clone())
            .await
            .unwrap();

        let expected = not_advanced(Some(&bob), 31, 30);
        assert!(
            matches!(
                &outcome.stopped,
                Some((user, StopReason::Protocol(got))) if *user == bob && *got == expected
            ),
            "{:?}",
            outcome.stopped
        );
        assert_eq!(outcome.checkpoints, users);
        assert_eq!(outcome.handled_events, 0);
        assert!(handler.cursors.lock().unwrap().is_empty());
        assert_eq!(reader.reads(), [(bob.clone(), 30)]);
    }

    /// A shutdown signalled before `run` is called stops the Run before its first Read:
    /// `stopped` names the first user with `Shutdown`, nothing is read or handled, and every
    /// user keeps the Cursor they were given.
    #[tokio::test]
    async fn a_shutdown_signalled_before_the_run_stops_it_before_any_read() {
        let (alice, bob) = (key(), key());
        let reader = Streams::new(vec![
            (&alice, vec![event(&alice, 11)]),
            (&bob, vec![event(&bob, 31)]),
        ]);
        let handler = recorder();
        let users = vec![
            (alice.clone(), EventCursor::new(10)),
            (bob, EventCursor::new(30)),
        ];
        let (_shutdown_tx, shutdown_rx) = watch::channel(true);

        let outcome = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(users.clone())
            .await
            .unwrap();

        assert!(
            matches!(&outcome.stopped, Some((user, StopReason::Shutdown)) if *user == alice),
            "{:?}",
            outcome.stopped
        );
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.handled_events, 0);
        assert_eq!(outcome.checkpoints, users);
        assert!(reader.reads().is_empty(), "{:?}", reader.reads());
        assert!(handler.cursors.lock().unwrap().is_empty());
    }

    /// The future of each Consumer's `run` is `Send`, so an Indexer can `tokio::spawn` a Run.
    /// A compile-time check: this function only has to build, and is never called.
    #[allow(dead_code, reason = "a compile-time check, never called")]
    fn the_future_of_a_run_is_send(stream: &StreamConsumer<String>, feed: &FeedConsumer<String>) {
        fn assert_send(_: &impl Send) {}
        assert_send(&stream.run(Vec::new()));
        assert_send(&feed.run(EventCursor::new(0)));
    }

    /// A Homeserver that never answers: each Read of an Event stream signals shutdown once it
    /// is asked for, and then waits for ever, recording whose stream was asked for.
    struct NeverAnswers {
        shutdown_tx: watch::Sender<bool>,
        reads: Mutex<Vec<PublicKey>>,
    }

    #[async_trait::async_trait]
    impl StreamReader for &'static NeverAnswers {
        async fn read_stream(
            &self,
            _hs_pubkey: &PublicKey,
            user_pubkey: &PublicKey,
            _cursor: EventCursor,
            _limit: u16,
            _path: &str,
        ) -> Result<Vec<StreamEvent>, HsError> {
            self.reads.lock().unwrap().push(user_pubkey.clone());
            self.shutdown_tx.send(true).unwrap();
            std::future::pending().await
        }
    }

    /// A shutdown signalled during a Read that never answers ends the Run at once: the Read
    /// is dropped, `stopped` names that user with `Shutdown`, they keep the Cursor they were
    /// given, the next user is not read, and the Handler is not called.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_during_a_read_that_never_answers_stops_the_run_at_once() {
        let (bob, carol) = (key(), key());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let reader: &'static NeverAnswers = leak(NeverAnswers {
            shutdown_tx,
            reads: Mutex::default(),
        });
        let handler = recorder();
        let users = vec![
            (bob.clone(), EventCursor::new(30)),
            (carol, EventCursor::new(50)),
        ];
        let consumer = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap();
        let started = tokio::time::Instant::now();

        let outcome = tokio::time::timeout(Duration::from_secs(1), consumer.run(users.clone()))
            .await
            .expect("the Run waited on a Read after shutdown")
            .unwrap();

        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(
            matches!(&outcome.stopped, Some((user, StopReason::Shutdown)) if *user == bob),
            "{:?}",
            outcome.stopped
        );
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.checkpoints, users);
        assert_eq!(outcome.handled_events, 0);
        assert_eq!(*reader.reads.lock().unwrap(), [bob]);
        assert!(handler.cursors.lock().unwrap().is_empty());
    }

    /// A shutdown signal whose sender is gone can no longer turn `true`: the Run waits for
    /// each Read and handles every user as if it were there.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_signal_whose_sender_is_gone_does_not_stop_the_run() {
        let slow = SlowUsers::new(Duration::from_secs(1));
        let handler = recorder();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        drop(shutdown_tx);

        let outcome = Watcher::stream(slow.reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(slow.users())
            .await
            .unwrap();

        assert!(outcome.stopped.is_none(), "{:?}", outcome.stopped);
        assert_eq!(*handler.cursors.lock().unwrap(), [11, 12, 13, 31]);
    }

    /// A shutdown signalled while the Handler waits on an Event does not cut that call short:
    /// the Handler finishes the Event, the user's Checkpoint is that Event's, and the Run
    /// stops before the user's next Event, naming them with `Shutdown`.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_while_the_handler_waits_lets_it_finish_the_event() {
        let (alice, bob) = (key(), key());
        let reader = Streams::new(vec![
            (&alice, vec![event(&alice, 11), event(&alice, 12)]),
            (&bob, vec![event(&bob, 31)]),
        ]);
        let handler = leak(Recorder {
            wait_at_cursor: Some(11),
            ..Recorder::default()
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let consumer = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap();
        let mut run = pin!(consumer.run(vec![
            (alice.clone(), EventCursor::new(10)),
            (bob.clone(), EventCursor::new(30)),
        ]));

        tokio::select! {
            outcome = &mut run => panic!("the Run ended before its Handler waited: {outcome:?}"),
            () = handler.waiting.notified() => {}
        }
        shutdown_tx.send(true).unwrap();
        tokio::time::sleep(Duration::from_secs(3_600)).await;
        handler.gate.notify_one();
        let outcome = run.await.unwrap();

        assert!(
            matches!(&outcome.stopped, Some((user, StopReason::Shutdown)) if *user == alice),
            "{:?}",
            outcome.stopped
        );
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(outcome.handled_events, 1);
        assert_eq!(
            outcome.checkpoints,
            vec![
                (alice.clone(), EventCursor::new(11)),
                (bob, EventCursor::new(30))
            ]
        );
        assert_eq!(*handler.cursors.lock().unwrap(), [11]);
        assert_eq!(reader.reads(), [(alice, 10)]);
    }

    /// A caller that drops the future of `run` while the Handler waits, as a `select!` does,
    /// aborts the Run's task: the Handler is never called again, not even once its wait could
    /// end, so the task cannot overlap a next Run on the same Consumer.
    #[tokio::test(start_paused = true)]
    async fn dropping_the_future_of_a_run_while_the_handler_waits_aborts_its_task() {
        let (alice, bob) = (key(), key());
        let reader = Streams::new(vec![
            (&alice, vec![event(&alice, 11), event(&alice, 12)]),
            (&bob, vec![event(&bob, 31)]),
        ]);
        let handler: &'static Recorder = leak(Recorder {
            wait_at_cursor: Some(11),
            ..Recorder::default()
        });
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let consumer = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap();

        tokio::select! {
            outcome = consumer.run(vec![
                (alice.clone(), EventCursor::new(10)),
                (bob, EventCursor::new(30)),
            ]) => panic!("the Run ended while its Handler waited: {outcome:?}"),
            () = handler.waiting.notified() => {}
        }
        handler.gate.notify_one();
        tokio::time::sleep(Duration::from_secs(3_600)).await;

        assert_eq!(*handler.cursors.lock().unwrap(), [11]);
        assert_eq!(reader.reads(), [(alice, 10)]);
    }

    /// A Homeserver that answers only after the caller gave up on the Run (a `timeout` that
    /// dropped its future) gets no Event handed to the Handler, and no further Read.
    #[tokio::test(start_paused = true)]
    async fn a_read_answered_after_the_future_of_its_run_was_dropped_is_never_handled() {
        let slow = SlowUsers::new(Duration::from_secs(60));
        let handler = recorder();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let consumer = Watcher::stream(slow.reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap();

        let run = tokio::time::timeout(Duration::from_secs(1), consumer.run(slow.users())).await;
        tokio::time::sleep(Duration::from_secs(3_600)).await;

        assert!(
            run.is_err(),
            "the Read takes a minute, so the timeout fires"
        );
        assert!(handler.cursors.lock().unwrap().is_empty());
        // `SlowStreams` records a Read once it has answered: Alice's never did, and Bob's
        // was never asked for.
        let reads = slow.reader.streams.reads();
        assert!(reads.is_empty(), "{reads:?}");
    }

    /// The Handler's own error: the Cursor of the Event it failed on.
    #[derive(Debug, PartialEq, Eq)]
    struct FailedAt(u64);

    impl std::fmt::Display for FailedAt {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "handler failed at cursor {}", self.0)
        }
    }

    /// Records the Cursors of the Events it gets, and fails on the Event at `fail_at`.
    struct FailingAt {
        fail_at: u64,
        cursors: Mutex<Vec<u64>>,
    }

    #[async_trait::async_trait]
    impl EventHandler<StreamEvent, FailedAt> for &'static FailingAt {
        async fn handle(
            &self,
            event: &StreamEvent,
            _hs_pubkey: &PublicKey,
        ) -> Result<(), FailedAt> {
            let cursor = event.cursor.id();
            if cursor == self.fail_at {
                return Err(FailedAt(cursor));
            }
            self.cursors.lock().unwrap().push(cursor);
            Ok(())
        }
    }

    fn failing_at(fail_at: u64) -> &'static FailingAt {
        leak(FailingAt {
            fail_at,
            cursors: Mutex::default(),
        })
    }

    /// A Handler panic stops the Run at that user and keeps every Checkpoint: the Run returns
    /// `Ok`, Alice has moved, Bob sits after the last Event handled before the panic, Carol
    /// keeps her Cursor and is not read, and `stopped` names Bob.
    #[tokio::test]
    async fn a_handler_panic_stops_the_run_at_that_user_and_keeps_every_checkpoint() {
        let (alice, bob, carol) = (key(), key(), key());
        let reader = Streams::new(vec![
            (&alice, vec![event(&alice, 11), event(&alice, 15)]),
            (
                &bob,
                vec![event(&bob, 21), event(&bob, 22), event(&bob, 23)],
            ),
            (&carol, vec![event(&carol, 31)]),
        ]);
        let handler: &'static Recorder = leak(Recorder {
            panic_at_cursor: Some(22),
            ..Recorder::default()
        });
        let users = vec![
            (alice.clone(), EventCursor::new(10)),
            (bob.clone(), EventCursor::new(20)),
            (carol.clone(), EventCursor::new(30)),
        ];
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let outcome = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(users)
            .await
            .unwrap();

        assert!(
            matches!(&outcome.stopped, Some((user, StopReason::Panicked)) if *user == bob),
            "{:?}",
            outcome.stopped
        );
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(
            outcome.checkpoints,
            vec![
                (alice.clone(), EventCursor::new(15)),
                (bob.clone(), EventCursor::new(21)),
                (carol, EventCursor::new(30)),
            ]
        );
        assert_eq!(outcome.handled_events, 3);
        assert_eq!(reader.reads(), [(alice, 10), (bob, 20)]);
        assert_eq!(*handler.cursors.lock().unwrap(), [11, 15, 21]);
    }

    /// A Handler that panics before it returns its future, as a `handle` written by hand
    /// without `#[async_trait]` can.
    struct PanicsBeforeItsFuture;

    impl EventHandler<StreamEvent, String> for PanicsBeforeItsFuture {
        fn handle<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 self,
            _event: &'life1 StreamEvent,
            _hs_pubkey: &'life2 PublicKey,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            panic!("the handler panicked early")
        }
    }

    /// A Handler that panics before it returns its future stops the Run as one that panics
    /// while its future is polled: the Run returns `Ok`, `stopped` names that user with
    /// `Panicked`, and every user keeps their Checkpoint.
    #[tokio::test]
    async fn a_handler_that_panics_before_returning_its_future_stops_the_run() {
        let (alice, bob) = (key(), key());
        let reader = Streams::new(vec![
            (&alice, vec![event(&alice, 11)]),
            (&bob, vec![event(&bob, 31)]),
        ]);
        let users = vec![
            (alice.clone(), EventCursor::new(10)),
            (bob, EventCursor::new(30)),
        ];
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let outcome = Watcher::stream(reader, key())
            .handler(PanicsBeforeItsFuture)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(users.clone())
            .await
            .unwrap();

        assert!(
            matches!(&outcome.stopped, Some((user, StopReason::Panicked)) if *user == alice),
            "{:?}",
            outcome.stopped
        );
        assert_eq!(outcome.checkpoints, users);
        assert_eq!(outcome.handled_events, 0);
        assert_eq!(reader.reads(), [(alice, 10)]);
    }

    /// A panic's message is its first 256 bytes at most, cut on a char boundary, whether
    /// `panic!` gave a `&str` or a `String`. A payload that is no text has a fixed message.
    #[test]
    fn a_panic_message_is_its_first_256_bytes_or_a_fixed_text() {
        assert_eq!(
            panic_message(&"the handler panicked"),
            "the handler panicked"
        );
        // "€" is 3 bytes: 85 of them fit in 256 bytes, and the 86th would be cut through.
        assert_eq!(panic_message(&"€".repeat(100)), "€".repeat(85));
        assert_eq!(panic_message(&7_u8), "the panic carries no message");
    }

    /// Panics on every Read of an Event stream, as a bug outside the Handler would.
    struct PanickingReader;

    #[async_trait::async_trait]
    impl StreamReader for PanickingReader {
        async fn read_stream(
            &self,
            _hs_pubkey: &PublicKey,
            _user_pubkey: &PublicKey,
            _cursor: EventCursor,
            _limit: u16,
            _path: &str,
        ) -> Result<Vec<StreamEvent>, HsError> {
            panic!("the reader panicked");
        }
    }

    /// A panic outside the Handler still fails the Run with `WatcherError::Panicked`: it is
    /// not taken for a Stop reason.
    #[tokio::test]
    async fn a_panic_outside_the_handler_fails_the_run() {
        let handler = recorder();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let result = Watcher::stream(PanickingReader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(vec![(key(), EventCursor::new(10))])
            .await;

        assert!(matches!(result, Err(WatcherError::Panicked)), "{result:?}");
        assert!(handler.cursors.lock().unwrap().is_empty());
    }

    /// A Handler error ends that user's Batch only: the Run lists the user with the Handler's
    /// own error, typed, their Checkpoint is the last Event handled, and the next user is
    /// read. `handled_events` counts the Events handled before the one that failed.
    #[tokio::test]
    async fn a_handler_error_ends_that_users_batch_and_the_next_user_is_read() {
        let (alice, bob) = (key(), key());
        let reader = Streams::new(vec![
            (
                &alice,
                vec![event(&alice, 11), event(&alice, 12), event(&alice, 13)],
            ),
            (&bob, vec![event(&bob, 31)]),
        ]);
        let handler = failing_at(12);
        let users = vec![
            (alice.clone(), EventCursor::new(10)),
            (bob.clone(), EventCursor::new(30)),
        ];
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let outcome = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(users)
            .await
            .unwrap();

        assert!(
            matches!(
                outcome.failures.as_slice(),
                [(user, WatcherError::Handler(FailedAt(12)))] if *user == alice
            ),
            "{:?}",
            outcome.failures
        );
        assert_eq!(
            outcome.checkpoints,
            vec![
                (alice.clone(), EventCursor::new(11)),
                (bob.clone(), EventCursor::new(31)),
            ]
        );
        assert_eq!(outcome.handled_events, 2);
        assert_eq!(reader.reads(), [(alice, 10), (bob, 30)]);
        assert_eq!(*handler.cursors.lock().unwrap(), [11, 31]);
    }

    /// A user stuck on a failing Event appears in `failures` on every Run and does not move:
    /// each Run reads them from the same Checkpoint, and never past the Event.
    #[tokio::test]
    async fn a_user_stuck_on_a_failing_event_is_listed_on_every_run_and_does_not_move() {
        let (alice, bob) = (key(), key());
        let reader = Streams::in_turn(vec![
            (
                &alice,
                vec![
                    vec![event(&alice, 11), event(&alice, 12), event(&alice, 13)],
                    vec![event(&alice, 12), event(&alice, 13)],
                    vec![event(&alice, 12), event(&alice, 13)],
                ],
            ),
            (&bob, vec![vec![event(&bob, 31)], vec![event(&bob, 32)]]),
        ]);
        let handler = failing_at(12);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let consumer = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap();

        let mut users = vec![
            (alice.clone(), EventCursor::new(10)),
            (bob.clone(), EventCursor::new(30)),
        ];
        for _ in 0..3 {
            let outcome = consumer.run(users).await.unwrap();
            assert!(
                matches!(
                    outcome.failures.as_slice(),
                    [(user, WatcherError::Handler(FailedAt(12)))] if *user == alice
                ),
                "{:?}",
                outcome.failures
            );
            assert_eq!(
                outcome.checkpoints[0],
                (alice.clone(), EventCursor::new(11))
            );
            users = outcome.checkpoints;
        }

        assert_eq!(users[1], (bob.clone(), EventCursor::new(32)));
        assert_eq!(
            reader.reads(),
            [
                (alice.clone(), 10),
                (bob.clone(), 30),
                (alice.clone(), 11),
                (bob.clone(), 31),
                (alice, 11),
                (bob, 32),
            ]
        );
        assert_eq!(*handler.cursors.lock().unwrap(), [11, 31, 32]);
    }

    /// Makes one Run over Alice, Bob and Carol, in that order, where the Read of Bob's Event
    /// stream fails with `kind` and the two others have Events.
    async fn run_where_the_second_read_fails(kind: HsErrorKind) -> SecondReadFailed {
        let (alice, bob, carol) = (key(), key(), key());
        let reader = Streams::answering(vec![
            (&alice, vec![Ok(vec![event(&alice, 11), event(&alice, 12)])]),
            (&bob, vec![Err(kind)]),
            (&carol, vec![Ok(vec![event(&carol, 51)])]),
        ]);
        let handler = recorder();
        let users = vec![
            (alice.clone(), EventCursor::new(10)),
            (bob.clone(), EventCursor::new(30)),
            (carol.clone(), EventCursor::new(50)),
        ];
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let outcome = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(users)
            .await
            .unwrap();

        SecondReadFailed {
            alice,
            bob,
            carol,
            outcome,
            reads: reader.reads(),
            handled: handler.cursors.lock().unwrap().clone(),
        }
    }

    /// What [`run_where_the_second_read_fails`] saw from outside.
    struct SecondReadFailed {
        alice: PublicKey,
        bob: PublicKey,
        carol: PublicKey,
        outcome: StreamOutcome<String>,
        reads: Vec<(PublicKey, u64)>,
        handled: Vec<u64>,
    }

    /// A refused Read ends that user's Batch only: the user is listed under `failures` with
    /// the Homeserver's error and keeps the Cursor they were given, the next user is read,
    /// and the Run did not stop. Refused is a Read answered as not found, rejected with any
    /// other status (`408` included), over its size cap, malformed, or refused by the SDK.
    #[tokio::test]
    async fn a_refused_read_ends_that_users_batch_and_the_next_user_is_read() {
        for kind in [
            HsErrorKind::NotFound("gone".into()),
            HsErrorKind::Rejected(400, "no".into()),
            HsErrorKind::Rejected(403, "no".into()),
            HsErrorKind::Rejected(408, "no".into()),
            HsErrorKind::TooLarge {
                got: 1_048_577,
                max: 1_048_576,
            },
            HsErrorKind::malformed("bad url"),
            HsErrorKind::Sdk("no record".into()),
        ] {
            let expected = kind.to_string();
            let run = run_where_the_second_read_fails(kind).await;
            let SecondReadFailed {
                alice, bob, carol, ..
            } = run;

            assert!(
                matches!(
                    run.outcome.failures.as_slice(),
                    [(user, WatcherError::Homeserver(error))]
                        if *user == bob
                            && error.op == HsOp::ReadStream
                            && error.kind.to_string() == expected
                ),
                "{expected}: {:?}",
                run.outcome.failures
            );
            assert!(
                run.outcome.stopped.is_none(),
                "{expected}: {:?}",
                run.outcome.stopped
            );
            assert_eq!(
                run.outcome.checkpoints,
                vec![
                    (alice.clone(), EventCursor::new(12)),
                    (bob.clone(), EventCursor::new(30)),
                    (carol.clone(), EventCursor::new(51)),
                ],
                "{expected}"
            );
            assert_eq!(run.outcome.handled_events, 3, "{expected}");
            assert_eq!(run.reads, [(alice, 10), (bob, 30), (carol, 50)]);
            assert_eq!(run.handled, [11, 12, 51], "{expected}");
        }
    }

    /// A Homeserver failure stops the Run at the user whose Read failed: `stopped` names
    /// that user, with the Homeserver's error as the `StopReason`, which is not also listed
    /// under `failures`. That user and the later ones keep their Cursors, the later ones are
    /// not read, and the earlier users keep the Checkpoints they reached. A Homeserver
    /// failure is a Read that timed out, a transport failure, a `5xx`, or a Read still rate
    /// limited after the Client's retries.
    #[tokio::test]
    async fn a_homeserver_failure_stops_the_run_and_keeps_the_earlier_checkpoints() {
        for kind in [
            HsErrorKind::Timeout,
            HsErrorKind::transport("connection reset"),
            HsErrorKind::ServerError(503, "down".into()),
            HsErrorKind::RateLimited("slow down".into()),
        ] {
            let expected = kind.to_string();
            let run = run_where_the_second_read_fails(kind).await;
            let SecondReadFailed {
                alice, bob, carol, ..
            } = run;

            assert!(
                matches!(
                    &run.outcome.stopped,
                    Some((user, StopReason::Homeserver(error)))
                        if *user == bob
                            && error.op == HsOp::ReadStream
                            && error.kind.to_string() == expected
                ),
                "{expected}: {:?}",
                run.outcome.stopped
            );
            assert!(
                run.outcome.failures.is_empty(),
                "{expected}: {:?}",
                run.outcome.failures
            );
            assert_eq!(
                run.outcome.checkpoints,
                vec![
                    (alice.clone(), EventCursor::new(12)),
                    (bob.clone(), EventCursor::new(30)),
                    (carol, EventCursor::new(50)),
                ],
                "{expected}"
            );
            assert_eq!(run.outcome.handled_events, 2, "{expected}");
            assert_eq!(run.reads, [(alice, 10), (bob, 30)]);
            assert_eq!(run.handled, [11, 12], "{expected}");
        }
    }

    /// The failure that stops a Run is its stop reason only: a user whose Batch ended before
    /// the stop is still listed under `failures`, and the user the Run stopped at is not.
    #[tokio::test]
    async fn the_failure_that_stops_a_run_is_not_listed_under_failures() {
        let (alice, bob, carol) = (key(), key(), key());
        let reader = Streams::answering(vec![
            (&alice, vec![Err(HsErrorKind::NotFound("gone".into()))]),
            (&bob, vec![Err(HsErrorKind::Timeout)]),
            (&carol, vec![Ok(vec![event(&carol, 51)])]),
        ]);
        let handler = recorder();
        let users = vec![
            (alice.clone(), EventCursor::new(10)),
            (bob.clone(), EventCursor::new(30)),
            (carol, EventCursor::new(50)),
        ];
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let outcome = Watcher::stream(reader, key())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(users.clone())
            .await
            .unwrap();

        assert!(
            matches!(
                outcome.failures.as_slice(),
                [(user, WatcherError::Homeserver(error))]
                    if *user == alice && matches!(error.kind, HsErrorKind::NotFound(_))
            ),
            "{:?}",
            outcome.failures
        );
        assert!(
            matches!(
                &outcome.stopped,
                Some((user, StopReason::Homeserver(error)))
                    if *user == bob && matches!(error.kind, HsErrorKind::Timeout)
            ),
            "{:?}",
            outcome.stopped
        );
        assert_eq!(outcome.checkpoints, users);
        assert_eq!(reader.reads(), [(alice, 10), (bob, 30)]);
        assert!(handler.cursors.lock().unwrap().is_empty());
    }

    /// Answers as [`Streams`] does, after each Read has taken `read_time` on the clock.
    #[derive(Clone, Copy)]
    struct SlowStreams {
        streams: &'static Streams,
        read_time: Duration,
    }

    #[async_trait::async_trait]
    impl StreamReader for SlowStreams {
        async fn read_stream(
            &self,
            hs_pubkey: &PublicKey,
            user_pubkey: &PublicKey,
            cursor: EventCursor,
            limit: u16,
            path: &str,
        ) -> Result<Vec<StreamEvent>, HsError> {
            tokio::time::sleep(self.read_time).await;
            self.streams
                .read_stream(hs_pubkey, user_pubkey, cursor, limit, path)
                .await
        }
    }

    /// Alice, with the Events 11 to 13 after her Cursor 10, and Bob, with the Event 31 after
    /// his Cursor 30, on a Homeserver whose every Read takes `read_time`.
    struct SlowUsers {
        alice: PublicKey,
        bob: PublicKey,
        reader: SlowStreams,
    }

    impl SlowUsers {
        fn new(read_time: Duration) -> Self {
            let (alice, bob) = (key(), key());
            let streams = Streams::new(vec![
                (
                    &alice,
                    vec![event(&alice, 11), event(&alice, 12), event(&alice, 13)],
                ),
                (&bob, vec![event(&bob, 31)]),
            ]);
            Self {
                alice,
                bob,
                reader: SlowStreams { streams, read_time },
            }
        }

        /// The users of a Run: Alice from her Cursor, then Bob from his.
        fn users(&self) -> Vec<(PublicKey, EventCursor)> {
            vec![
                (self.alice.clone(), EventCursor::new(10)),
                (self.bob.clone(), EventCursor::new(30)),
            ]
        }
    }

    /// A Budget spent while reading Alice stops the Run after her: `stopped` names Alice with
    /// `BudgetSpent`, she has moved, and Bob is not read and keeps his Cursor.
    #[tokio::test(start_paused = true)]
    async fn a_budget_spent_while_reading_a_user_stops_the_run_after_them() {
        let slow = SlowUsers::new(Duration::from_secs(61));
        let SlowUsers { alice, bob, .. } = &slow;
        let handler = recorder();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let outcome = Watcher::stream(slow.reader, key())
            .handler(handler)
            .budget(Duration::from_secs(60))
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(slow.users())
            .await
            .unwrap();

        assert!(
            matches!(&outcome.stopped, Some((user, StopReason::BudgetSpent)) if user == alice),
            "{:?}",
            outcome.stopped
        );
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert_eq!(
            outcome.checkpoints,
            vec![
                (alice.clone(), EventCursor::new(13)),
                (bob.clone(), EventCursor::new(30)),
            ]
        );
        assert_eq!(slow.reader.streams.reads(), [(alice.clone(), 10)]);
        assert_eq!(*handler.cursors.lock().unwrap(), [11, 12, 13]);
    }

    /// A Budget spent while reading a user whose Batch a Handler error ended still stops the
    /// Run after them: Alice is listed under `failures` and named with `BudgetSpent`, she
    /// sits after the last Event handled before the error, and Bob is not read and keeps his
    /// Cursor.
    #[tokio::test(start_paused = true)]
    async fn a_budget_spent_on_a_user_whose_batch_ended_early_names_them_in_both() {
        let slow = SlowUsers::new(Duration::from_secs(61));
        let SlowUsers { alice, bob, .. } = &slow;
        let handler = failing_at(12);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);

        let outcome = Watcher::stream(slow.reader, key())
            .handler(handler)
            .budget(Duration::from_secs(60))
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(slow.users())
            .await
            .unwrap();

        assert!(
            matches!(
                outcome.failures.as_slice(),
                [(user, WatcherError::Handler(FailedAt(12)))] if user == alice
            ),
            "{:?}",
            outcome.failures
        );
        assert!(
            matches!(&outcome.stopped, Some((user, StopReason::BudgetSpent)) if user == alice),
            "{:?}",
            outcome.stopped
        );
        assert_eq!(
            outcome.checkpoints,
            vec![
                (alice.clone(), EventCursor::new(11)),
                (bob.clone(), EventCursor::new(30)),
            ]
        );
        assert_eq!(slow.reader.streams.reads(), [(alice.clone(), 10)]);
        assert_eq!(*handler.cursors.lock().unwrap(), [11]);
    }

    /// Makes one Run over Alice and Bob, each Read taking a minute, with `budget` if set.
    async fn run_over_two_users_reading_a_minute_each(
        budget: Option<Duration>,
    ) -> StreamOutcome<String> {
        let slow = SlowUsers::new(Duration::from_secs(60));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut builder = Watcher::stream(slow.reader, key()).handler(recorder());
        if let Some(budget) = budget {
            builder = builder.budget(budget);
        }

        builder
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(slow.users())
            .await
            .unwrap()
    }

    /// A Budget that runs out while reading the last user does not stop the Run: it read
    /// every user.
    #[tokio::test(start_paused = true)]
    async fn a_budget_that_runs_out_after_the_last_user_does_not_stop_the_run() {
        let outcome = run_over_two_users_reading_a_minute_each(Some(Duration::from_secs(90))).await;

        assert!(outcome.stopped.is_none(), "{:?}", outcome.stopped);
        assert_eq!(outcome.handled_events, 4);
    }

    /// A Run has no Budget unless it is set: however long its Reads take, it reads every
    /// user.
    #[tokio::test(start_paused = true)]
    async fn a_run_without_a_budget_reads_every_user_however_long_it_takes() {
        let outcome = run_over_two_users_reading_a_minute_each(None).await;

        assert!(outcome.stopped.is_none(), "{:?}", outcome.stopped);
        assert_eq!(outcome.handled_events, 4);
    }

    /// An events limit of zero, or a path that does not start with `/`, is rejected at build
    /// time.
    #[test]
    fn a_misconfigured_consumer_is_rejected_at_build_time() {
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let build = |limit, path: &str| {
            Watcher::stream(Streams::new(vec![]), key())
                .handler(recorder())
                .events_limit(limit)
                .path(path)
                .shutdown(shutdown_rx.clone())
                .build()
        };

        assert!(build(1, "/pub/").is_ok());
        assert_eq!(build(0, "/pub/").err(), Some(ConfigError::ZeroEventsLimit));
        assert_eq!(
            build(1, "pub/").err(),
            Some(ConfigError::InvalidPath {
                path: "pub/".into()
            })
        );
        assert_eq!(
            build(1, "pub/").unwrap_err().to_string(),
            r#"the event-stream path must start with '/', got "pub/""#
        );
    }
}
