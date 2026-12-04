use std::fmt::{Debug, Display};
use std::pin::pin;
use std::sync::Arc;

use futures::future::{select, Either};
use pubky::{EventCursor, PublicKey};
use tokio::sync::watch::{self, Receiver};
use tracing::{debug, warn};

use super::{
    run_consumer, shutdown_signalled, validate_limit, ConfigError, FeedOutcome, Missing,
    WatcherError, DEFAULT_EVENTS_LIMIT,
};
use crate::protocol::FeedBatch;
use crate::run::{EventLineOutcome, FromEventLine, Run, RunOutcome};
use crate::{EventHandler, FeedEvent, FeedReader};

/// Builds a [`FeedConsumer`]: see [`Watcher::feed`](super::Watcher::feed). It sets the
/// Handler ([`Self::handler`]), the events limit ([`Self::events_limit`]) and the shutdown
/// signal ([`Self::shutdown`]).
#[must_use = "a builder does nothing until `build` is called"]
pub struct FeedConsumerBuilder<H> {
    hs_pubkey: PublicKey,
    handler: H,
    events_limit: u16,
    reader: Arc<dyn FeedReader>,
    shutdown_rx: Receiver<bool>,
}

impl<H> Debug for FeedConsumerBuilder<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeedConsumerBuilder")
            .field("hs_pubkey", &self.hs_pubkey)
            .field("events_limit", &self.events_limit)
            .finish_non_exhaustive()
    }
}

impl FeedConsumerBuilder<Missing> {
    pub(super) fn new<C>(client: C, hs_pubkey: PublicKey) -> Self
    where
        C: FeedReader,
    {
        Self {
            hs_pubkey,
            handler: Missing,
            events_limit: DEFAULT_EVENTS_LIMIT,
            reader: Arc::new(client),
            shutdown_rx: watch::channel(false).1,
        }
    }
}

impl<H> FeedConsumerBuilder<H> {
    /// The most Events a Run asks for ([`DEFAULT_EVENTS_LIMIT`] by default). Zero is
    /// rejected by [`Self::build`]. A Batch that holds more fails the Run.
    pub fn events_limit(mut self, limit: u16) -> Self {
        self.events_limit = limit;
        self
    }

    /// The Handler each Event goes to: an [`EventHandler`] of [`FeedEvent`]s, whose
    /// error a failed Run gives back as [`WatcherError::Handler`].
    pub fn handler<NewH>(self, handler: NewH) -> FeedConsumerBuilder<NewH> {
        FeedConsumerBuilder {
            hs_pubkey: self.hs_pubkey,
            handler,
            events_limit: self.events_limit,
            reader: self.reader,
            shutdown_rx: self.shutdown_rx,
        }
    }

    /// The shutdown signal: once `shutdown_rx` turns `true`, a Run stops before its Read or
    /// its next Event, with [`FeedOutcome::completed`](crate::FeedOutcome#structfield.completed)
    /// `false`. A Handler call is never cut short, and a Read in flight is dropped. Without
    /// it, a Run never stops early.
    pub fn shutdown(mut self, shutdown_rx: Receiver<bool>) -> Self {
        self.shutdown_rx = shutdown_rx;
        self
    }

    /// Builds the Feed consumer. Fails on an events limit of zero.
    /// The error is a [`ConfigError`].
    pub fn build<Err>(self) -> Result<FeedConsumer<Err>, ConfigError>
    where
        H: EventHandler<FeedEvent, Err> + 'static,
        Err: Display + Debug + Send + Sync + 'static,
    {
        validate_limit(self.events_limit)?;
        Ok(FeedConsumer {
            config: Arc::new(Config {
                hs_pubkey: self.hs_pubkey,
                handler: Arc::new(self.handler),
                events_limit: self.events_limit,
                reader: self.reader,
                shutdown_rx: self.shutdown_rx,
            }),
        })
    }
}

struct Config<Err> {
    hs_pubkey: PublicKey,
    handler: Arc<dyn EventHandler<FeedEvent, Err>>,
    events_limit: u16,
    reader: Arc<dyn FeedReader>,
    shutdown_rx: Receiver<bool>,
}

/// A Feed consumer: a Consumer that reads a Homeserver's Events feed, one Batch per
/// [`Self::run`]. `Err` is its Handler's error.
pub struct FeedConsumer<Err> {
    config: Arc<Config<Err>>,
}

impl<Err> Debug for FeedConsumer<Err> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeedConsumer")
            .field("hs_pubkey", &self.config.hs_pubkey)
            .field("events_limit", &self.config.events_limit)
            .finish_non_exhaustive()
    }
}

impl<Err> FeedConsumer<Err>
where
    Err: Display + Debug + Send + Sync + 'static,
{
    /// Makes one Run: reads the Batch after `cursor`, hands each Event to the Handler in
    /// order, and returns the Checkpoint to start the next Run from.
    ///
    /// The Batch is checked before any Event is handled, with the Protocol checks
    /// [`FeedBatch::check_limit`], that it holds no more Events than asked for, and
    /// [`FeedBatch::closing_cursor`]: its Cursor must be a number, a Batch with Events must
    /// close with one that advances past `cursor`, and a Batch with no Events must not move
    /// it. A Protocol violation fails the Run with [`WatcherError::Protocol`]. An Events feed
    /// that answers with a failed status, or with a Batch over the size cap, is no Protocol
    /// violation: the Read fails with an [`HsError`](crate::HsError), and the Run with
    /// [`WatcherError::Homeserver`]. An idle Homeserver answers no Events, and the Cursor stays
    /// where it was. A Handler error fails the Run.
    ///
    /// An Event line that is not `PUT <uri>` or `DEL <uri>` is skipped, and the Checkpoint
    /// moves past it. A Batch's such lines are logged once, with their count and the first of
    /// them.
    ///
    /// The loop that catches up, one Run after the other, and when to back the Homeserver off
    /// instead, are in the crate's `feed_consumer` example (`examples/feed_consumer.rs`).
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future aborts the Run's task, and its Checkpoint is lost: see
    /// [`run_on_own_task`](crate::run::run_on_own_task#cancel-safety). To end a Run and keep its
    /// Checkpoint, use the shutdown signal ([`FeedConsumerBuilder::shutdown`]).
    ///
    /// # Panics
    ///
    /// Outside a Tokio runtime with its time driver: see
    /// [`run_on_own_task`](crate::run::run_on_own_task#panics).
    pub async fn run(&self, cursor: EventCursor) -> Result<FeedOutcome, WatcherError<Err>> {
        let run = Arc::new(FeedRun {
            config: self.config.clone(),
            cursor,
        });
        let read_run = run.clone();
        run_consumer(run.instance_name(), &run.config.hs_pubkey, async move {
            read_run.read().await
        })
        .await
    }
}

/// One Run of a [`FeedConsumer`], as a [`Run`], so each Event is handled in its
/// [`Run::event_span`].
struct FeedRun<Err> {
    config: Arc<Config<Err>>,
    cursor: EventCursor,
}

#[async_trait::async_trait]
impl<Err> Run<FeedEvent, WatcherError<Err>> for FeedRun<Err>
where
    Err: Display + Debug + Send + Sync + 'static,
{
    fn instance_name(&self) -> &'static str {
        "FeedConsumer"
    }

    fn hs_pubkey(&self) -> &PublicKey {
        &self.config.hs_pubkey
    }

    async fn handle(&self, event: &FeedEvent) -> Result<(), WatcherError<Err>> {
        self.config
            .handler
            .handle(event, &self.config.hs_pubkey)
            .await
            .map_err(WatcherError::Handler)
    }

    // Never called: `FeedConsumer::run` runs `read`.
    async fn run_internal(self: Arc<Self>) -> Result<RunOutcome, WatcherError<Err>> {
        Ok(RunOutcome::Completed)
    }
}

impl<Err> FeedRun<Err>
where
    Err: Display + Debug + Send + Sync + 'static,
{
    async fn read(&self) -> Result<FeedOutcome, WatcherError<Err>> {
        let config = &self.config;
        if *config.shutdown_rx.borrow() {
            return Ok(FeedOutcome::interrupted(self.cursor, 0));
        }

        debug!(
            cursor = self.cursor.id(),
            limit = config.events_limit,
            "Polling events"
        );
        let read = config
            .reader
            .read_feed(&config.hs_pubkey, self.cursor, config.events_limit);
        let lines = match select(read, pin!(shutdown_signalled(&config.shutdown_rx))).await {
            Either::Left((read, _)) => read?,
            Either::Right(_) => return Ok(FeedOutcome::interrupted(self.cursor, 0)),
        };
        if lines.is_empty() {
            debug!("No new events");
            return Ok(FeedOutcome::completed(self.cursor, 0));
        }

        let batch = FeedBatch::split(&lines);
        batch.check_limit(config.events_limit)?;
        let closing_cursor = batch.closing_cursor(self.cursor)?;

        let mut handled_events = 0;
        let mut unrecognized_lines = 0;
        let mut first_unrecognized = None;
        for line in &batch.event_lines {
            if *config.shutdown_rx.borrow() {
                debug!(
                    processed_events = handled_events,
                    "Shutdown detected; the batch is read again next run"
                );
                return Ok(FeedOutcome::interrupted(self.cursor, handled_events));
            }

            match FeedEvent::from_event_line(line) {
                Ok(EventLineOutcome::Parsed(event)) => {
                    self.handle_event(&event).await?;
                    handled_events += 1;
                }
                Ok(EventLineOutcome::Skipped) => {}
                Ok(EventLineOutcome::Unrecognized { reason }) => {
                    unrecognized_lines += 1;
                    first_unrecognized.get_or_insert(reason);
                }
                Err(never) => match never {},
            }
        }

        // One log line per Batch: a Homeserver chooses how many such lines it sends
        if let Some(reason) = first_unrecognized {
            warn!(
                unrecognized_lines,
                %reason,
                "Skipped the batch's unrecognized event lines; the reason is the first one's"
            );
        }

        Ok(FeedOutcome::completed(closing_cursor, handled_events))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    use pubky::{EventCursor, Keypair, PublicKey};
    use tokio::sync::watch;

    use crate::fixtures::{leak, not_advanced};
    use crate::{
        ConfigError, EventHandler, EventType, FeedEvent, FeedReader, HsError, HsErrorKind, HsOp,
        ProtocolViolation, Watcher, WatcherError,
    };

    /// The Handler's own error: the number of the call it failed on, counted from zero.
    #[derive(Debug, PartialEq, Eq)]
    struct HandlerFailed(usize);

    impl std::fmt::Display for HandlerFailed {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "handler failed on event {}", self.0)
        }
    }

    /// Answers every read with `lines`, recording the Cursors and limits asked for.
    struct Lines {
        lines: Vec<String>,
        reads: Mutex<Vec<(u64, u16)>>,
    }

    impl Lines {
        fn new(lines: &[&str]) -> &'static Self {
            leak(Self {
                lines: lines.iter().map(|line| line.to_string()).collect(),
                reads: Mutex::default(),
            })
        }
    }

    #[async_trait::async_trait]
    impl FeedReader for &'static Lines {
        async fn read_feed(
            &self,
            _hs_pubkey: &PublicKey,
            cursor: EventCursor,
            limit: u16,
        ) -> Result<Vec<String>, HsError> {
            self.reads.lock().unwrap().push((cursor.id(), limit));
            Ok(self.lines.clone())
        }
    }

    /// Fails every read, as a Homeserver that is down.
    struct Down;

    #[async_trait::async_trait]
    impl FeedReader for Down {
        async fn read_feed(
            &self,
            hs_pubkey: &PublicKey,
            _cursor: EventCursor,
            _limit: u16,
        ) -> Result<Vec<String>, HsError> {
            Err(HsError::new(
                hs_pubkey,
                HsOp::ReadFeed,
                HsErrorKind::ServerError(503, "down".into()),
            ))
        }
    }

    /// Never answers a read, and signals shutdown once it is asked.
    struct NeverAnswers {
        shutdown_tx: watch::Sender<bool>,
    }

    #[async_trait::async_trait]
    impl FeedReader for NeverAnswers {
        async fn read_feed(
            &self,
            _hs_pubkey: &PublicKey,
            _cursor: EventCursor,
            _limit: u16,
        ) -> Result<Vec<String>, HsError> {
            self.shutdown_tx.send(true).unwrap();
            std::future::pending().await
        }
    }

    /// Records the Events it gets. Shuts the Consumer down once it has recorded
    /// `shutdown_after_events` of them, fails its call `fail_at_call` (counted from zero,
    /// over every Run it serves), or panics on the Event at `panic_at_index`.
    #[derive(Default)]
    struct Recorder {
        events: Mutex<Vec<FeedEvent>>,
        /// The Homeserver each recorded Event came with.
        homeservers: Mutex<Vec<PublicKey>>,
        /// The calls made so far, the failed one included.
        calls: AtomicUsize,
        shutdown_after_events: Option<(usize, watch::Sender<bool>)>,
        fail_at_call: Option<usize>,
        panic_at_index: Option<usize>,
    }

    #[async_trait::async_trait]
    impl EventHandler<FeedEvent, HandlerFailed> for &'static Recorder {
        async fn handle(
            &self,
            event: &FeedEvent,
            hs_pubkey: &PublicKey,
        ) -> Result<(), HandlerFailed> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail_at_call == Some(call) {
                return Err(HandlerFailed(call));
            }
            let mut events = self.events.lock().unwrap();
            if self.panic_at_index == Some(events.len()) {
                let n = events.len();
                drop(events); // unpoisoned, for the test to read
                panic!("the handler panicked on event {n}");
            }
            events.push(event.clone());
            self.homeservers.lock().unwrap().push(hs_pubkey.clone());
            if let Some((after, shutdown)) = &self.shutdown_after_events {
                if events.len() == *after {
                    shutdown.send(true).unwrap();
                }
            }
            Ok(())
        }
    }

    fn hs_pubkey() -> PublicKey {
        Keypair::random().public_key()
    }

    async fn run(
        reader: impl FeedReader,
        handler: &'static Recorder,
        cursor: u64,
    ) -> Result<crate::FeedOutcome, WatcherError<HandlerFailed>> {
        Watcher::feed(reader, hs_pubkey())
            .handler(handler)
            .build()
            .expect("a valid configuration")
            .run(EventCursor::new(cursor))
            .await
    }

    /// The Events are handed over in order, and the Checkpoint moves to the Batch's Cursor.
    #[tokio::test]
    async fn a_batch_is_handled_and_moves_the_checkpoint() {
        let handler = leak(Recorder::default());
        let reader = Lines::new(&["PUT pubky://a/pub/x", "DEL pubky://a/pub/y", "cursor: 12"]);

        let outcome = run(reader, handler, 10).await.unwrap();

        assert_eq!(outcome.checkpoint, EventCursor::new(12));
        assert_eq!(outcome.handled_events, 2);
        assert!(outcome.completed);
        let events = handler.events.lock().unwrap();
        assert_eq!(events[0].event_type, EventType::Put);
        assert_eq!(events[1].uri(), "pubky://a/pub/y");
    }

    /// One Handler serves two Consumers, and each call names the Homeserver of the Consumer
    /// that made it: the one to read the Event's Resource from.
    #[tokio::test]
    async fn each_event_comes_with_the_homeserver_that_delivered_it() {
        let handler = leak(Recorder::default());
        let (first, second) = (hs_pubkey(), hs_pubkey());

        for hs in [&first, &second] {
            let reader = Lines::new(&["PUT pubky://a/pub/x", "cursor: 11"]);
            let outcome = Watcher::feed(reader, hs.clone())
                .handler(handler)
                .build()
                .expect("a valid configuration")
                .run(EventCursor::new(10))
                .await
                .unwrap();
            assert_eq!(outcome.handled_events, 1);
        }

        assert_eq!(*handler.homeservers.lock().unwrap(), [first, second]);
    }

    /// Unrecognized lines are skipped, and still let the Checkpoint move.
    #[tokio::test]
    async fn unrecognized_lines_are_skipped() {
        let handler = leak(Recorder::default());
        let reader = Lines::new(&["garbage", "PUT pubky://a/pub/x", "cursor: 11"]);

        let outcome = run(reader, handler, 10).await.unwrap();

        assert_eq!(outcome.checkpoint, EventCursor::new(11));
        assert_eq!(outcome.handled_events, 1);
    }

    /// An idle Homeserver answers no lines, or only the Cursor it was read from: no Events,
    /// and the Checkpoint stays.
    #[tokio::test]
    async fn an_idle_homeserver_keeps_the_checkpoint() {
        for lines in [vec![], vec!["cursor: 7"]] {
            let handler = leak(Recorder::default());

            let outcome = run(Lines::new(&lines), handler, 7).await.unwrap();

            assert_eq!(outcome.checkpoint, EventCursor::new(7), "{lines:?}");
            assert_eq!(outcome.handled_events, 0);
            assert!(outcome.completed);
        }
    }

    /// A Batch whose Cursor is missing, no number, does not advance past the one read from, or
    /// moves without Events fails the Run before any Event is handled.
    #[tokio::test]
    async fn a_batch_with_a_bad_cursor_fails_before_any_event() {
        for (lines, expected) in [
            (
                vec!["PUT pubky://a/pub/x"],
                ProtocolViolation::MissingCursor,
            ),
            (
                vec!["PUT pubky://a/pub/x", "cursor: nope"],
                ProtocolViolation::MalformedCursor { raw: "nope".into() },
            ),
            (
                vec!["PUT pubky://a/pub/x", "cursor: 10"],
                not_advanced(None, 10, 10),
            ),
            (
                vec!["PUT pubky://a/pub/x", "cursor: 9"],
                not_advanced(None, 10, 9),
            ),
            (
                vec!["cursor: 11"],
                ProtocolViolation::CursorMovedWithoutEvents {
                    requested: EventCursor::new(10),
                    got: EventCursor::new(11),
                },
            ),
        ] {
            let handler = leak(Recorder::default());

            let error = run(Lines::new(&lines), handler, 10).await.unwrap_err();

            assert!(
                matches!(&error, WatcherError::Protocol(got) if *got == expected),
                "{lines:?}: {error:?}"
            );
            assert!(handler.events.lock().unwrap().is_empty(), "{lines:?}");
        }
    }

    /// A Batch with more Events than asked for is a Protocol violation too: the Run fails
    /// and none of them is handled.
    #[tokio::test]
    async fn a_batch_over_the_events_limit_fails_the_run_before_any_event_is_handled() {
        let handler = leak(Recorder::default());
        let reader = Lines::new(&[
            "PUT pubky://a/pub/x",
            "PUT pubky://a/pub/y",
            "PUT pubky://a/pub/z",
            "cursor: 13",
        ]);

        let error = Watcher::feed(reader, hs_pubkey())
            .handler(handler)
            .events_limit(2)
            .build()
            .expect("a valid configuration")
            .run(EventCursor::new(10))
            .await
            .unwrap_err();

        let expected = ProtocolViolation::TooManyEvents {
            user_pubkey: None,
            got: 3,
            limit: 2,
        };
        assert!(
            matches!(&error, WatcherError::Protocol(got) if *got == expected),
            "{error:?}"
        );
        assert!(handler.events.lock().unwrap().is_empty());
    }

    /// A Run stopped by shutdown is not an error. Its Checkpoint is the Cursor it started
    /// from, so the next Run reads the Batch again and no Event is skipped.
    #[tokio::test]
    async fn a_run_stopped_by_shutdown_keeps_the_checkpoint() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handler = leak(Recorder {
            shutdown_after_events: Some((1, shutdown_tx)),
            ..Recorder::default()
        });
        let reader = Lines::new(&["PUT pubky://a/pub/x", "PUT pubky://a/pub/y", "cursor: 12"]);

        let outcome = Watcher::feed(reader, hs_pubkey())
            .handler(handler)
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(EventCursor::new(10))
            .await
            .unwrap();

        assert!(!outcome.completed);
        assert_eq!(outcome.checkpoint, EventCursor::new(10));
        assert_eq!(outcome.handled_events, 1);
    }

    /// A shutdown signalled during a Read that never answers ends the Run at once: the Read
    /// is dropped, and the Checkpoint is the Cursor the Run started from.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_during_a_read_that_never_answers_stops_the_run_at_once() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let consumer = Watcher::feed(NeverAnswers { shutdown_tx }, hs_pubkey())
            .handler(leak(Recorder::default()))
            .shutdown(shutdown_rx)
            .build()
            .unwrap();

        let run = consumer.run(EventCursor::new(10));
        let outcome = tokio::time::timeout(Duration::from_secs(1), run)
            .await
            .expect("the Run waited on a Read after shutdown")
            .unwrap();

        assert!(!outcome.completed);
        assert_eq!(outcome.checkpoint, EventCursor::new(10));
    }

    /// A Consumer shut down before the Run does not read.
    #[tokio::test]
    async fn a_run_after_shutdown_does_not_read() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        shutdown_tx.send(true).unwrap();
        let reader = Lines::new(&["PUT pubky://a/pub/x", "cursor: 12"]);

        let outcome = Watcher::feed(reader, hs_pubkey())
            .handler(leak(Recorder::default()))
            .shutdown(shutdown_rx)
            .build()
            .unwrap()
            .run(EventCursor::new(10))
            .await
            .unwrap();

        assert!(!outcome.completed);
        assert_eq!(outcome.checkpoint, EventCursor::new(10));
        assert!(reader.reads.lock().unwrap().is_empty());
    }

    /// A failed Read or a failed Handler fails the Run.
    #[tokio::test]
    async fn a_failed_read_or_handler_fails_the_run() {
        let error = run(Down, leak(Recorder::default()), 10).await.unwrap_err();
        assert!(
            matches!(&error, WatcherError::Homeserver(e) if e.op == HsOp::ReadFeed),
            "{error:?}"
        );

        let failing = leak(Recorder {
            fail_at_call: Some(1),
            ..Recorder::default()
        });
        let reader = Lines::new(&["PUT pubky://a/pub/x", "PUT pubky://a/pub/y", "cursor: 11"]);
        let error = run(reader, failing, 10).await.unwrap_err();
        assert!(
            matches!(error, WatcherError::Handler(HandlerFailed(1))),
            "{error:?}"
        );
        assert_eq!(error.to_string(), "handler failed on event 1");
    }

    /// A Consumer keeps nothing of a failed Run: its next Run, from the same Cursor, hands
    /// the Handler the whole Batch again, the Events handled before the failure included.
    #[tokio::test]
    async fn the_run_after_a_failed_one_handles_the_whole_batch_again() {
        let handler = leak(Recorder {
            fail_at_call: Some(1),
            ..Recorder::default()
        });
        let reader = Lines::new(&["PUT pubky://a/pub/x", "PUT pubky://a/pub/y", "cursor: 12"]);
        let consumer = Watcher::feed(reader, hs_pubkey())
            .handler(handler)
            .build()
            .expect("a valid configuration");

        assert!(consumer.run(EventCursor::new(10)).await.is_err());
        let outcome = consumer.run(EventCursor::new(10)).await.unwrap();

        assert_eq!(outcome.checkpoint, EventCursor::new(12));
        let events = handler.events.lock().unwrap();
        let uris: Vec<_> = events.iter().map(FeedEvent::uri).collect();
        assert_eq!(
            uris,
            ["pubky://a/pub/x", "pubky://a/pub/x", "pubky://a/pub/y"]
        );
    }

    /// A Handler panic fails a Feed consumer's Run with `WatcherError::Panicked`, so it
    /// returns no Checkpoint and the next Run reads the Batch again.
    #[tokio::test]
    async fn a_handler_panic_fails_the_run() {
        let panicking = leak(Recorder {
            panic_at_index: Some(1),
            ..Recorder::default()
        });
        let reader = Lines::new(&["PUT pubky://a/pub/x", "PUT pubky://a/pub/y", "cursor: 11"]);

        let result = run(reader, panicking, 10).await;

        assert!(matches!(result, Err(WatcherError::Panicked)), "{result:?}");
        assert_eq!(panicking.events.lock().unwrap().len(), 1);
    }

    /// The limit is passed to the Homeserver, and zero is rejected at build time.
    #[tokio::test]
    async fn the_events_limit_is_requested_and_must_not_be_zero() {
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let reader = Lines::new(&[]);

        let _ = Watcher::feed(reader, hs_pubkey())
            .handler(leak(Recorder::default()))
            .events_limit(7)
            .shutdown(shutdown_rx.clone())
            .build()
            .unwrap()
            .run(EventCursor::new(3))
            .await
            .unwrap();
        assert_eq!(*reader.reads.lock().unwrap(), [(3, 7)]);

        let zero = Watcher::feed(Lines::new(&[]), hs_pubkey())
            .handler(leak(Recorder::default()))
            .events_limit(0)
            .shutdown(shutdown_rx)
            .build::<HandlerFailed>();
        assert_eq!(zero.err(), Some(ConfigError::ZeroEventsLimit));
    }
}
