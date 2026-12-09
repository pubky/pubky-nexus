//! The Consumers: ready-made ways to consume one Homeserver's Events, for an Indexer that
//! needs no more than a Handler and a place to keep Cursors.
//!
//! [`Watcher::feed`] builds a Feed consumer, which reads a Homeserver's Events feed: every
//! user it hosts, under one Cursor. [`Watcher::stream`] builds a Stream consumer, which reads
//! the Event streams of chosen User pubkeys on one Homeserver, with one Cursor each. Each is
//! given a Handler, and each call makes one Run and returns its Checkpoint, or one per User
//! pubkey; where it is stored is the Indexer's choice.

#![allow(
    clippy::result_large_err,
    clippy::large_enum_variant,
    reason = "the errors carry the keys involved (a `PublicKey` is about 200 bytes); a run holds at most one per user"
)]

mod feed_consumer;
mod stream_consumer;

use std::fmt::{Debug, Display};
use std::future::Future;

use pubky::{EventCursor, PublicKey};
use thiserror::Error;
use tokio::sync::watch::Receiver;

use crate::run::{wait_on_own_task, Panicked, SLOW_RUN_THRESHOLD};
use crate::{FeedReader, HsError, ProtocolViolation, StreamReader};

pub use feed_consumer::{FeedConsumer, FeedConsumerBuilder};
pub use stream_consumer::{
    StopReason, StreamConsumer, StreamConsumerBuilder, StreamOutcome, DEFAULT_STREAM_PATH,
};

/// The Events a Run asks for when the builder sets no limit.
/// Set another with [`FeedConsumerBuilder::events_limit`] or
/// [`StreamConsumerBuilder::events_limit`].
pub const DEFAULT_EVENTS_LIMIT: u16 = 100;

/// Why a builder refused to build its Consumer: see [`FeedConsumerBuilder::build`] and
/// [`StreamConsumerBuilder::build`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The events limit ([`FeedConsumerBuilder::events_limit`],
    /// [`StreamConsumerBuilder::events_limit`]) is zero, so a Run could never read an Event.
    #[error("the events limit must be greater than zero")]
    ZeroEventsLimit,
    /// The Event stream's path ([`StreamConsumerBuilder::path`]) does not start with `/`.
    #[error("the event-stream path must start with '/', got {path:?}")]
    InvalidPath {
        /// The path given to [`StreamConsumerBuilder::path`].
        path: String,
    },
}

/// An error of a Consumer's Run. `Err` is the Handler's own error, given back as it was
/// returned.
///
/// [`FeedConsumer::run`] fails with `Homeserver`, `Protocol`, `Handler` or `Panicked`.
///
/// [`StreamConsumer::run`] fails only with `DuplicateUser` or `Panicked`: the Run could not
/// be made, or panicked outside the Handler. Whatever else went wrong, it returns `Ok` with
/// every Checkpoint. A `Homeserver` or `Handler` error that ended one user's Batch is listed
/// in [`StreamOutcome::failures`], and what stopped the Run is a [`StopReason`] in
/// [`StreamOutcome::stopped`], with the user it stopped at.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WatcherError<Err> {
    /// A Read of the Homeserver failed, with an [`HsError`]. In
    /// [`StreamOutcome::failures`], the Homeserver refused the Read of that user's Event
    /// stream; a Homeserver that cannot be read stops the Run instead, as
    /// [`StopReason::Homeserver`].
    #[error(transparent)]
    Homeserver(#[from] HsError),
    /// The Homeserver's answer is a Protocol violation, as a [`ProtocolViolation`] says.
    /// Only a [`FeedConsumer`]'s Run returns it: a [`StreamConsumer`]'s Run stops, with
    /// [`StopReason::Protocol`].
    #[error(transparent)]
    Protocol(#[from] ProtocolViolation),
    /// The Handler failed on an Event; the Events before it were handled.
    /// `Err` is what the [`EventHandler`](crate::EventHandler) returned. A
    /// [`FeedConsumer`]'s Run fails with it; a [`StreamConsumer`]'s Run ends that user's
    /// Batch and lists it in [`StreamOutcome::failures`].
    ///
    /// The error is displayed but is not this variant's `source()`: `Err` need not implement
    /// [`std::error::Error`], so a `Box<dyn Error>` or a `String` can be one. A reporter that
    /// walks a `WatcherError`'s chain stops at the Handler's message, so match this variant to
    /// reach the Handler's error and its causes.
    #[error("{0}")]
    Handler(Err),
    /// A Run of a [`StreamConsumer`] was given `user_pubkey` more than once, each with its
    /// own Cursor. [`StreamConsumer::run`] checks its users before any Read, so nothing was
    /// read and nothing was handled.
    #[error("the run lists the user {} twice", .user_pubkey.z32())]
    DuplicateUser {
        /// The User pubkey listed twice.
        user_pubkey: PublicKey,
    },
    /// The Run's task panicked; the panic is logged, not returned, and the Run's Checkpoints
    /// are lost. A Run whose runtime shut down while its caller still waited fails with it
    /// too. A [`StreamConsumer`]'s Run fails with it only for a panic outside the
    /// Handler: see [`StopReason::Panicked`]. An Indexer's own [`Run`](crate::run::Run)
    /// reports a panic with [`RunError::Panicked`](crate::run::RunError::Panicked).
    #[error("the watcher run panicked")]
    Panicked,
}

/// A builder whose Handler is not set yet.
/// [`FeedConsumerBuilder::handler`] and [`StreamConsumerBuilder::handler`]
/// replace it.
///
/// Calling `build` on a builder that still holds it does not compile:
///
/// ```compile_fail
/// # use pubky_watcher::{Watcher, WatcherClient};
/// # fn example(hs_pubkey: pubky::PublicKey) -> Result<(), Box<dyn std::error::Error>> {
/// let consumer = Watcher::feed(WatcherClient::mainnet()?, hs_pubkey).build()?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Default)]
pub struct Missing;

/// How a Run of a [`FeedConsumer`] ended.
///
/// Bind it and store its Checkpoint, as the example on [`Watcher`] does. An Outcome left
/// unused is a warning, as its Checkpoint is lost with it. With the warning denied, this does
/// not compile:
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// # use pubky_watcher::{FeedConsumer, WatcherError};
/// # async fn example(
/// #     consumer: FeedConsumer<String>,
/// #     cursor: pubky::EventCursor,
/// # ) -> Result<(), WatcherError<String>> {
/// consumer.run(cursor).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
#[must_use = "the Outcome holds the Checkpoint to store: the next Run starts from it"]
pub struct FeedOutcome {
    /// The Checkpoint: the Cursor the Run returns, with every Event before it handled. It is
    /// the one an Indexer may store.
    /// Pass it to the next [`FeedConsumer::run`].
    pub checkpoint: EventCursor,
    /// The Events handed to the Handler.
    /// Each went to the Handler's [`EventHandler::handle`](crate::EventHandler::handle).
    pub handled_events: usize,
    /// Whether the Run handled everything it read. A Run stopped by the shutdown signal
    /// ([`FeedConsumerBuilder::shutdown`]) returns `false`, with the Cursor it started from as
    /// its Checkpoint, so the next Run reads the Batch again.
    pub completed: bool,
}

impl FeedOutcome {
    fn completed(checkpoint: EventCursor, handled_events: usize) -> Self {
        Self {
            checkpoint,
            handled_events,
            completed: true,
        }
    }

    fn interrupted(checkpoint: EventCursor, handled_events: usize) -> Self {
        Self {
            checkpoint,
            handled_events,
            completed: false,
        }
    }
}

/// The crate's entry type: picks the Consumer of one Homeserver. [`Watcher::feed`] builds a
/// Feed consumer, which reads its Events feed, and [`Watcher::stream`] a Stream consumer,
/// which reads the Event streams of chosen User pubkeys.
///
/// ```no_run
/// # use pubky::{EventCursor, PublicKey};
/// # use pubky_watcher::{EventHandler, FeedEvent, Watcher, WatcherClient};
/// # struct MyHandler;
/// # #[async_trait::async_trait]
/// # impl EventHandler<FeedEvent, String> for MyHandler {
/// #     async fn handle(&self, _event: &FeedEvent, _hs: &PublicKey) -> Result<(), String> {
/// #         Ok(())
/// #     }
/// # }
/// # async fn example(
/// #     hs_pubkey: PublicKey,
/// #     cursor: EventCursor,
/// # ) -> Result<(), Box<dyn std::error::Error>> {
/// let consumer = Watcher::feed(WatcherClient::mainnet()?, hs_pubkey)
///     .handler(MyHandler)
///     .build()?;
/// let outcome = consumer.run(cursor).await?;
/// // store outcome.checkpoint
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Watcher;

impl Watcher {
    /// A Feed consumer of the Homeserver `hs_pubkey`: it reads its Events feed, which covers
    /// every user it hosts under one Cursor. The Handler gets each
    /// [`FeedEvent`](crate::FeedEvent).
    pub fn feed<C>(client: C, hs_pubkey: PublicKey) -> FeedConsumerBuilder<Missing>
    where
        C: FeedReader,
    {
        FeedConsumerBuilder::new(client, hs_pubkey)
    }

    /// A Stream consumer of the Homeserver `hs_pubkey`: it reads the Event streams of chosen
    /// User pubkeys on it. The users are not given here: each [`StreamConsumer::run`] takes
    /// them, each with the Cursor to read it from, and returns one Checkpoint per User pubkey.
    /// The Handler gets each [`StreamEvent`](crate::StreamEvent).
    ///
    /// ```no_run
    /// # use pubky::{EventCursor, PublicKey};
    /// # use pubky_watcher::{EventHandler, StreamEvent, Watcher, WatcherClient};
    /// # use tokio::sync::watch::Receiver;
    /// # struct MyHandler;
    /// # #[async_trait::async_trait]
    /// # impl EventHandler<StreamEvent, String> for MyHandler {
    /// #     async fn handle(&self, _event: &StreamEvent, _hs: &PublicKey) -> Result<(), String> {
    /// #         Ok(())
    /// #     }
    /// # }
    /// # async fn example(
    /// #     hs_pubkey: PublicKey,
    /// #     users: Vec<(PublicKey, EventCursor)>,
    /// #     shutdown_rx: Receiver<bool>,
    /// # ) -> Result<(), Box<dyn std::error::Error>> {
    /// let consumer = Watcher::stream(WatcherClient::mainnet()?, hs_pubkey)
    ///     .handler(MyHandler)
    ///     .shutdown(shutdown_rx) // optional: without it, a Run never stops for shutdown
    ///     .build()?;
    /// let outcome = consumer.run(users).await?;
    /// // store outcome.checkpoints, and give the next Run outcome.next_users()
    /// # Ok(())
    /// # }
    /// ```
    pub fn stream<C>(client: C, hs_pubkey: PublicKey) -> StreamConsumerBuilder<Missing>
    where
        C: StreamReader,
    {
        StreamConsumerBuilder::new(client, hs_pubkey)
    }
}

/// Runs `read`, a Run of the Consumer `instance_name` on `hs_pubkey`, on its own task, as
/// [`run_on_own_task`](crate::run::run_on_own_task) does an Indexer's own, and returns its
/// outcome. A panic is [`WatcherError::Panicked`].
async fn run_consumer<T, Err>(
    instance_name: &'static str,
    hs_pubkey: &PublicKey,
    read: impl Future<Output = Result<T, WatcherError<Err>>> + Send + 'static,
) -> Result<T, WatcherError<Err>>
where
    T: Send + 'static,
    Err: Display + Debug + Send + 'static,
{
    match wait_on_own_task(instance_name, Some(hs_pubkey), SLOW_RUN_THRESHOLD, read).await {
        Ok(result) => result,
        Err(Panicked) => Err(WatcherError::Panicked),
    }
}

/// Ends once the shutdown signal is `true`, at once if it already is. A signal whose sender
/// is gone can no longer turn `true`, so it never ends then.
async fn shutdown_signalled(shutdown_rx: &Receiver<bool>) {
    if shutdown_rx
        .clone()
        .wait_for(|shutdown| *shutdown)
        .await
        .is_err()
    {
        std::future::pending::<()>().await;
    }
}

fn validate_limit(limit: u16) -> Result<(), ConfigError> {
    if limit == 0 {
        return Err(ConfigError::ZeroEventsLimit);
    }
    Ok(())
}
