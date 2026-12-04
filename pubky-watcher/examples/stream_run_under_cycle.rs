//! An Indexer's own [`Run`] over Event streams, under a [`Cycle`]: three Cycles over one
//! Homeserver, each giving it one Turn, in which the Run reads one Batch of the Event stream
//! of each of three User pubkeys. It keeps its Cursors in memory.
//!
//! Where a Stream consumer stops the Run on a Protocol violation, this one goes on to the
//! next user, with that user's Cursor left before the violation:
//!
//! - **More Events than asked for, or a Cursor that does not advance**
//!   ([`check_stream_limit`], [`check_stream_cursors`]): none of the Batch is handled.
//!   Today's [`WatcherClient`] cuts an Event stream at the limit, so the first never fires.
//! - **An Event of another User pubkey** ([`check_stream_user_pubkey`]): the Events before
//!   it are handled.
//!
//! Every later Turn stops at the same place while the Homeserver sends it; what becomes of
//! such a user is the Indexer's choice. A failed Read ends that user's Batch, as in a Stream
//! consumer, unless the Homeserver is unavailable, which fails the Run. The Run looks at the
//! Cycle's shutdown signal before each user's Read. From the workspace root:
//!
//! ```bash
//! cargo run -p pubky-watcher --example stream_run_under_cycle
//! ```
//!
//! The crate logs with `tracing`. This example prints instead of installing a subscriber.

use std::sync::Arc;

use async_trait::async_trait;
use pubky::{EventCursor, PublicKey};
use pubky_watcher::cycle::Cycle;
use pubky_watcher::protocol::{check_stream_cursors, check_stream_limit, check_stream_user_pubkey};
use pubky_watcher::run::{Run, RunOutcome};
use pubky_watcher::{StreamEvent, StreamReader, WatcherClient, DEFAULT_STREAM_PATH};
use tokio::sync::{watch, Mutex};

/// This example's error: any error, boxed. An Indexer would use its own type.
type BoxError = Box<dyn std::error::Error + Send + Sync>;

const STAGING_HOMESERVER: &str = "ufibwbmed6jeq9k4p583go95wofakh9fwpp4k734trq79pd9u1uy";
const CYCLES: usize = 3;
const EVENTS_PER_USER: u16 = 8;
const USER_PUBKEYS: [&str; 3] = [
    "wws1gjzowkp3aeacjku1mu9dewzor9mr6secjfreeskgz8as48gy",
    "5a1diz4pghi47ywdfyfzpit5f3bdomzt4pugpbmq4rngdd4iub4y",
    "68rkfi1d78baobycj6w4b7dga43o8qtnuhubban5at6qywrieb5y",
];

/// One Run over the Homeserver: for each user, reads the Batch after their Cursor, checks it,
/// prints each Event, and moves their Cursor past each Event handled.
struct PrintRun {
    hs_pubkey: PublicKey,
    reader: Arc<dyn StreamReader>,
    /// Each User pubkey with the Cursor to read it from: this example's Cursor store.
    cursors: Arc<Mutex<Vec<(PublicKey, EventCursor)>>>,
    /// The Cycle's shutdown signal, looked at before each user's Read.
    shutdown_rx: watch::Receiver<bool>,
}

#[async_trait]
impl Run<StreamEvent, BoxError> for PrintRun {
    fn instance_name(&self) -> &'static str {
        "stream_run_under_cycle"
    }

    fn hs_pubkey(&self) -> &PublicKey {
        &self.hs_pubkey
    }

    async fn handle(&self, event: &StreamEvent) -> Result<(), BoxError> {
        println!(
            "{} {} cursor={}",
            event.event_type,
            event.uri(),
            event.cursor
        );
        Ok(())
    }

    async fn run_internal(self: Arc<Self>) -> Result<RunOutcome, BoxError> {
        // Locked for the whole Run: the Cycle makes one Run at a time.
        let mut cursors = self.cursors.lock().await;
        for (user_pubkey, cursor) in cursors.iter_mut() {
            // The users read so far keep their moved Cursors.
            if *self.shutdown_rx.borrow() {
                println!("Shutdown: the run stops");
                break;
            }

            let read = self
                .reader
                .read_stream(
                    &self.hs_pubkey,
                    user_pubkey,
                    *cursor,
                    EVENTS_PER_USER,
                    DEFAULT_STREAM_PATH,
                )
                .await;
            let events = match read {
                Ok(events) => events,
                Err(error) if error.homeserver_unavailable() => return Err(error.into()),
                Err(error) => {
                    println!("{}: read failed: {error}", user_pubkey.z32());
                    continue;
                }
            };

            // Checked on the whole Batch before any Event is handled, so that a Batch with a
            // Protocol violation reaches no Handler and leaves the user's Cursor where it was.
            let violation = check_stream_limit(user_pubkey, EVENTS_PER_USER, &events)
                .err()
                .or_else(|| check_stream_cursors(user_pubkey, *cursor, &events).err());
            if let Some(violation) = violation {
                println!("{}: batch skipped: {violation}", user_pubkey.z32());
                continue;
            }

            for event in &events {
                // Checked per Event, so that the Events before one of another User pubkey
                // are handled and their Cursor kept.
                if let Err(violation) = check_stream_user_pubkey(user_pubkey, event) {
                    println!("{}: batch ended early: {violation}", user_pubkey.z32());
                    break;
                }
                self.handle_event(event).await?;
                *cursor = event.cursor;
            }
            println!("{}: cursor {cursor}", user_pubkey.z32());
        }
        Ok(RunOutcome::Completed)
    }
}

/// A Cycle over the staging Homeserver only: one Turn, one [`PrintRun`].
struct StagingCycle {
    reader: Arc<dyn StreamReader>,
    /// Each User pubkey with the Cursor to read it from: this example's Cursor store.
    cursors: Arc<Mutex<Vec<(PublicKey, EventCursor)>>>,
    shutdown_rx: watch::Receiver<bool>,
}

#[async_trait]
impl Cycle<StreamEvent, BoxError> for StagingCycle {
    type Error = BoxError;

    fn shutdown_rx(&self) -> watch::Receiver<bool> {
        self.shutdown_rx.clone()
    }

    async fn build_run(
        &self,
        hs_pubkey: &PublicKey,
    ) -> Result<Arc<dyn Run<StreamEvent, BoxError>>, BoxError> {
        Ok(Arc::new(PrintRun {
            hs_pubkey: hs_pubkey.clone(),
            reader: self.reader.clone(),
            cursors: self.cursors.clone(),
            shutdown_rx: self.shutdown_rx.clone(),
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
    // Each user, read from the start of their Event stream.
    let users = USER_PUBKEYS
        .into_iter()
        .map(|z32| PublicKey::try_from_z32(z32).map(|pubkey| (pubkey, EventCursor::new(0))))
        .collect::<Result<Vec<_>, _>>()?;

    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let cycle = StagingCycle {
        reader: Arc::new(WatcherClient::mainnet()?),
        cursors: Arc::new(Mutex::new(users)),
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
