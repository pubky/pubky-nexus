//! An Indexer's own [`Run`] under a [`Cycle`]: five Cycles over one Homeserver, each giving
//! it one Turn, in which the Run reads one Batch of its Events feed.
//!
//! An Indexer takes this path when it brings its own Cursor store, Retry queue or backoff.
//! The example keeps its Cursor in memory, checks each Batch with the Protocol checks
//! [`FeedBatch::check_limit`] and [`FeedBatch::closing_cursor`] before handling any Event,
//! and fails fast on any error, a Protocol violation included. From the workspace root:
//!
//! ```bash
//! cargo run -p pubky-watcher --example run_under_cycle
//! ```
//!
//! The crate logs with `tracing`. This example prints instead of installing a subscriber.

use std::sync::Arc;

use async_trait::async_trait;
use pubky::{EventCursor, PublicKey};
use pubky_watcher::cycle::Cycle;
use pubky_watcher::protocol::FeedBatch;
use pubky_watcher::run::{Run, RunOutcome};
use pubky_watcher::{FeedEvent, FeedReader, WatcherClient};
use tokio::sync::{watch, Mutex};

/// This example's error: any error, boxed. An Indexer would use its own type.
type BoxError = Box<dyn std::error::Error + Send + Sync>;

const STAGING_HOMESERVER: &str = "ufibwbmed6jeq9k4p583go95wofakh9fwpp4k734trq79pd9u1uy";
const CYCLES: usize = 5;
const EVENTS_PER_RUN: u16 = 8;

/// One Run over the Homeserver: reads the Batch after the Cursor, checks it, prints each
/// Event, and moves the Cursor once the Batch is handled.
struct PrintRun {
    hs_pubkey: PublicKey,
    reader: Arc<dyn FeedReader>,
    cursor: Arc<Mutex<EventCursor>>,
}

#[async_trait]
impl Run<FeedEvent, BoxError> for PrintRun {
    fn instance_name(&self) -> &'static str {
        "run_under_cycle"
    }

    fn hs_pubkey(&self) -> &PublicKey {
        &self.hs_pubkey
    }

    async fn handle(&self, event: &FeedEvent) -> Result<(), BoxError> {
        println!("{} {}", event.event_type, event.uri());
        Ok(())
    }

    async fn run_internal(self: Arc<Self>) -> Result<RunOutcome, BoxError> {
        let cursor = *self.cursor.lock().await;
        let lines = self
            .reader
            .read_feed(&self.hs_pubkey, cursor, EVENTS_PER_RUN)
            .await?;
        let batch = FeedBatch::split(&lines);
        // Checked before any Event is handled, so that a Batch with a Protocol violation
        // reaches no Handler and leaves the stored Cursor where it was.
        batch.check_limit(EVENTS_PER_RUN)?;
        let next = batch.closing_cursor(cursor)?;
        if !batch.has_events() {
            println!("No new events");
        }

        // `handle_event_line` parses each Event line with `FeedEvent`'s `FromEventLine`,
        // skips what it does not recognise, and hands the rest to `handle`.
        for line in &batch.event_lines {
            self.handle_event_line(line).await?;
        }

        *self.cursor.lock().await = next;
        println!("cursor: {next}");
        Ok(RunOutcome::Completed)
    }
}

/// A Cycle over the staging Homeserver only: one Turn, one [`PrintRun`].
struct StagingCycle {
    reader: Arc<dyn FeedReader>,
    cursor: Arc<Mutex<EventCursor>>,
    shutdown_rx: watch::Receiver<bool>,
}

#[async_trait]
impl Cycle<FeedEvent, BoxError> for StagingCycle {
    type Error = BoxError;

    fn shutdown_rx(&self) -> watch::Receiver<bool> {
        self.shutdown_rx.clone()
    }

    async fn build_run(
        &self,
        hs_pubkey: &PublicKey,
    ) -> Result<Arc<dyn Run<FeedEvent, BoxError>>, BoxError> {
        Ok(Arc::new(PrintRun {
            hs_pubkey: hs_pubkey.clone(),
            reader: self.reader.clone(),
            cursor: self.cursor.clone(),
        }))
    }

    async fn homeservers(&self) -> Result<Vec<PublicKey>, BoxError> {
        // `?` only because this is a constant: a list read from a database drops and logs a
        // value that does not parse, since an `Err` here ends the Cycle with no Turn.
        Ok(vec![PublicKey::try_from_z32(STAGING_HOMESERVER)?])
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let cycle = StagingCycle {
        reader: Arc::new(WatcherClient::mainnet()?),
        cursor: Arc::new(Mutex::new(EventCursor::new(0))),
        shutdown_rx,
    };

    for n in 1..=CYCLES {
        println!("Cycle {n}/{CYCLES}");
        let stats = cycle.run().await?.into_stats();
        if stats.count_ok() != 1 {
            return Err("the Run failed".into());
        }
    }
    Ok(())
}
