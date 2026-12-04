//! A Stream consumer: up to three Runs over the Event streams of three User pubkeys on one
//! Homeserver, built once with [`Watcher::stream`].
//!
//! Each Run is given the users, each with the Cursor to read it from, and returns one
//! Checkpoint per user; an Indexer would store them. The next Run is given `next_users()`.
//! A Run returns `Ok` even when a user or the Homeserver failed: `failures` and `stopped` say
//! what went wrong. The example runs again while a Checkpoint moves. From the workspace
//! root:
//!
//! ```bash
//! cargo run -p pubky-watcher --example stream_consumer
//! ```
//!
//! # Catching up
//!
//! A Run reads one Batch per user, so an Indexer that is behind makes one Run after the
//! other, as `main` does: **run again while a Checkpoint moves and the Run did not stop**
//! (`outcome.checkpoints` differ from the users given, and `outcome.stopped` is `None`),
//! **up to a bound of Runs**.
//! When nothing failed and nothing stopped the Run, a user's Checkpoint moves exactly when
//! their Batch had Events. A Checkpoint that moved may have more Events after it; one that
//! stayed means the Homeserver had none for that user, who has caught up. Store the
//! Checkpoints of every Run, a stopped one's too.
//!
//! A user's Checkpoint also stays when the Homeserver refused their Read, or the Handler
//! failed on the first Event of their Batch. Such a user does not keep the loop running, but
//! has not caught up: they are in `outcome.failures` again on each Run, until the cause is
//! gone. A Checkpoint also stays behind a Batch made only of stream events the SDK cannot
//! read, and that user looks caught up on every Run: see `StreamOutcome::checkpoints`.
//!
//! # When a Run stopped
//!
//! `outcome.stopped` names the user the Run stopped at, and why. Whatever the reason, give
//! the next Run `outcome.next_users()`, so that it reads the users this one did not reach
//! first.
//!
//! - **`StopReason::BudgetSpent`**: users are left. Run again if a Checkpoint moved. If none
//!   moved, end the loop: the users this Run did not reach go first the next time.
//! - **`StopReason::Homeserver` or `StopReason::Protocol`**: the Homeserver stopped the Run.
//!   Do not run again at once: back the Homeserver off, which is to wait before its next
//!   Run, for as long as the Indexer chooses. The crate does not do it: a Consumer keeps
//!   nothing from one Run to the next, so a loop that runs again at once sends Read after
//!   Read to a Homeserver that is down. `main` ends its loop where an Indexer would wait.
//! - **`StopReason::Shutdown`, `StopReason::Panicked`, or a reason added later**: the
//!   Indexer's own signal, or its Handler's panic. There is nothing to back off: end the
//!   loop.
//!
//! # The bound of Runs
//!
//! `main` runs this loop for at most three Runs (`RUNS`). The bound is part of the loop.
//! Without it the loop ends only when the Homeserver has no more Events for these users, and
//! a Homeserver that always answers with more keeps a Checkpoint moving on every Run. An
//! Indexer bounds the Runs per Homeserver per round, as `RUNS` does here, and then goes on
//! to its next Homeserver.

use std::time::Duration;

use async_trait::async_trait;
use pubky::{EventCursor, PublicKey};
use pubky_watcher::{EventHandler, StopReason, StreamEvent, Watcher, WatcherClient};

/// This example's error: any error, boxed. An Indexer would use its own type.
type BoxError = Box<dyn std::error::Error + Send + Sync>;

const STAGING_HOMESERVER: &str = "ufibwbmed6jeq9k4p583go95wofakh9fwpp4k734trq79pd9u1uy";
const RUNS: usize = 3;
const EVENTS_PER_USER: u16 = 8;
const RUN_BUDGET: Duration = Duration::from_secs(60);
const USER_PUBKEYS: [&str; 3] = [
    "wws1gjzowkp3aeacjku1mu9dewzor9mr6secjfreeskgz8as48gy",
    "5a1diz4pghi47ywdfyfzpit5f3bdomzt4pugpbmq4rngdd4iub4y",
    "68rkfi1d78baobycj6w4b7dga43o8qtnuhubban5at6qywrieb5y",
];

struct PrintingHandler;

#[async_trait]
impl EventHandler<StreamEvent, BoxError> for PrintingHandler {
    async fn handle(&self, event: &StreamEvent, _hs_pubkey: &PublicKey) -> Result<(), BoxError> {
        println!(
            "{} {} cursor={}",
            event.event_type,
            event.uri(),
            event.cursor
        );
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let client = WatcherClient::mainnet()?;
    let hs_pubkey = PublicKey::try_from_z32(STAGING_HOMESERVER)?;

    let consumer = Watcher::stream(client, hs_pubkey)
        .handler(PrintingHandler)
        .events_limit(EVENTS_PER_USER)
        .budget(RUN_BUDGET)
        .build()?;

    // The users of the first Run, each read from the start of their Event stream.
    let mut users = USER_PUBKEYS
        .into_iter()
        .map(|z32| PublicKey::try_from_z32(z32).map(|pubkey| (pubkey, EventCursor::new(0))))
        .collect::<Result<Vec<_>, _>>()?;

    for n in 1..=RUNS {
        println!("Run {n}/{RUNS}");
        // `?` loses the Checkpoints only of a Run that failed: see `StreamConsumer::run`.
        let outcome = consumer.run(users.clone()).await?;

        for (user_pubkey, error) in &outcome.failures {
            println!("{}: batch ended early: {error}", user_pubkey.z32());
        }

        // An Indexer would store `outcome.checkpoints` here, a stopped Run's too.
        let moved = outcome.checkpoints != users;
        users = outcome.next_users();

        match outcome.stopped {
            None if moved => {} // there may be more Events: run again
            None => {
                println!("every user has caught up");
                break;
            }
            // Users are left, and `next_users` puts them first: run again.
            Some((user_pubkey, StopReason::BudgetSpent)) if moved => {
                println!("Budget spent at {}: run again", user_pubkey.z32());
            }
            // The Homeserver stopped the Run: an Indexer would back it off here.
            Some((user_pubkey, reason @ (StopReason::Homeserver(_) | StopReason::Protocol(_)))) => {
                println!(
                    "the Homeserver stopped the Run at {}: {reason:?}",
                    user_pubkey.z32()
                );
                break;
            }
            // The shutdown signal, a Handler panic, a spent Budget where no Checkpoint moved,
            // or a reason added later: nothing to back off.
            Some((user_pubkey, reason)) => {
                println!("the Run stopped at {}: {reason:?}", user_pubkey.z32());
                break;
            }
        }
    }

    for (user_pubkey, checkpoint) in &users {
        println!("{}: checkpoint {checkpoint}", user_pubkey.z32());
    }
    Ok(())
}
