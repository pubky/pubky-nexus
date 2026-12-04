//! A Feed consumer: up to five Runs over one Homeserver's Events feed, built with
//! [`Watcher::feed`].
//!
//! Reads the public staging Homeserver, prints each Event, and reads each `PUT`'s Resource.
//! Each Run returns the Checkpoint to start the next one from; an Indexer would store it. The
//! example runs again while the Checkpoint moves. From the workspace root:
//!
//! ```bash
//! cargo run -p pubky-watcher --example feed_consumer
//! ```
//!
//! The crate logs with `tracing`. This example prints instead of installing a subscriber.
//!
//! # Catching up
//!
//! A Run reads one Batch, so an Indexer that is behind makes one Run after the other, as
//! `main` does: **run again while the Checkpoint moves, up to a bound of Runs.** A Run that
//! handled everything it read moves its Checkpoint exactly when its Batch had Events. A
//! Checkpoint that moved may have more Events after it; one that stayed means the Homeserver
//! had none, and the Indexer has caught up.
//!
//! The bound is part of the loop. Without it the loop ends only when the Homeserver has no
//! more Events, and a Homeserver that always answers with more keeps the Checkpoint moving
//! on every Run. An Indexer bounds the Runs per Homeserver per round, as `RUNS` does here,
//! and then goes on to its next Homeserver.
//!
//! - **A Run stopped by its shutdown signal** returns the Cursor it was given, so the same
//!   test ends the loop.
//! - **A Run that failed** returned no Checkpoint: the Cursor it was given is still the one
//!   to run from.
//! - **A Run that failed with `WatcherError::Homeserver` or `WatcherError::Protocol`** was
//!   stopped by the Homeserver. Do not run again at once: back the Homeserver off, which is
//!   to wait before its next Run, for as long as the Indexer chooses. The crate does not do
//!   it: a Consumer keeps nothing from one Run to the next, so a loop that runs again at once
//!   sends Read after Read to a Homeserver that is down. `main` ends at any failed Run.
//!
//! Compare Cursors; `handled_events` is not the test. It can be zero while the Checkpoint
//! moved (a Batch whose Event lines are no Event), and more than zero while the Checkpoint
//! stayed (a Run shut down inside its Batch).

use async_trait::async_trait;
use pubky::{EventCursor, PubkyResource, PublicKey};
use pubky_watcher::{EventHandler, EventType, FeedEvent, ResourceReader, Watcher, WatcherClient};

/// This example's error: any error, boxed. An Indexer would use its own type.
type BoxError = Box<dyn std::error::Error + Send + Sync>;

const STAGING_HOMESERVER: &str = "ufibwbmed6jeq9k4p583go95wofakh9fwpp4k734trq79pd9u1uy";
const RUNS: usize = 5;
const EVENTS_PER_RUN: u16 = 8;
/// How much of a Resource to print.
const PRINTED_BYTES: usize = 200;

/// Prints each Event, and the start of each written Resource.
struct ResourcePrintingHandler {
    client: WatcherClient,
}

#[async_trait]
impl EventHandler<FeedEvent, BoxError> for ResourcePrintingHandler {
    async fn handle(&self, event: &FeedEvent, hs_pubkey: &PublicKey) -> Result<(), BoxError> {
        println!("{} {}", event.event_type, event.uri());
        if event.event_type != EventType::Put {
            return Ok(());
        }

        // The Homeserver sent the URI, and nothing has checked it. One that is no Resource's
        // URI can never be handled, so `Ok` moves past the Event: an error would fail this Run,
        // and every Run after it, at the same Batch.
        let resource: PubkyResource = match event.uri().parse() {
            Ok(resource) => resource,
            Err(error) => {
                println!("  not the URI of a Resource: {error}");
                return Ok(());
            }
        };
        // Read from the Homeserver that delivered the Event, which holds the Resource even
        // while its User moves to another one.
        match self.client.read_resource(hs_pubkey, &resource).await {
            Ok(body) => {
                let shown = &body[..body.len().min(PRINTED_BYTES)];
                println!("  {} bytes: {}", body.len(), String::from_utf8_lossy(shown));
            }
            // The Resource may be gone by now, or be larger than a JSON Resource may be.
            Err(error) => println!("  {error}"),
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let hs_pubkey = PublicKey::try_from_z32(STAGING_HOMESERVER)?;
    let client = WatcherClient::mainnet()?;

    let consumer = Watcher::feed(client.clone(), hs_pubkey)
        .handler(ResourcePrintingHandler { client })
        .events_limit(EVENTS_PER_RUN)
        .build()?;

    let mut checkpoint = EventCursor::new(0);
    for n in 1..=RUNS {
        println!("Run {n}/{RUNS}, from cursor {checkpoint}");
        let outcome = consumer.run(checkpoint).await?;
        // An Indexer would store `outcome.checkpoint` here. Run again while it moves.
        if outcome.checkpoint == checkpoint {
            // Caught up, or, in an Indexer with a shutdown signal, shutting down.
            println!("caught up");
            break;
        }
        checkpoint = outcome.checkpoint;
    }

    println!("checkpoint: {checkpoint}");
    Ok(())
}
