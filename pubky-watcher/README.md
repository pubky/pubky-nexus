# pubky-watcher

`pubky-watcher` consumes [Pubky](https://pubky.org) Homeservers' Events for an Indexer: a
service that reads Events from Homeservers to build its own queryable view of their data,
such as a search engine, a moderation tool, an archive or an app-specific index. The crate
brings the Client that reads the Events, the Consumers that hand each Event to the Indexer's
Handler, and the Cycle that goes round every Homeserver the Indexer follows. The Indexer
brings the meaning: what an Event does, where Cursors are kept, and which Homeservers to
follow.

A Homeserver reports each write or delete of a Resource as an Event,
`PUT pubky://<user>/<path>` or `DEL pubky://<user>/<path>`. An Event names its Resource and
never carries its data: for a `PUT`, the Indexer reads the Resource itself, and it may be gone
by then.

| You want to consume | Use |
|---|---|
| Every user of one Homeserver | A Feed consumer |
| Chosen users on one Homeserver | A Stream consumer |
| Several Homeservers | One Consumer per Homeserver, in your own loop; they can share one Handler |
| With your own Retry queue, backoff or Event | Your own `Run` under a `Cycle` |

## Quick start: a Feed consumer

A Feed consumer reads a Homeserver's Events feed (`/events/`): the Events of every user it
hosts, under one Cursor. The crate re-exports `pubky` (`PublicKey`, `EventCursor`); depend on
`async-trait` yourself.

```rust,ignore
use pubky::{EventCursor, PublicKey};
use pubky_watcher::{EventHandler, FeedEvent, Watcher, WatcherClient};

// `Index`, its `index`, and `IndexError` with its `is_permanent` are yours.
#[async_trait::async_trait]
impl EventHandler<FeedEvent, IndexError> for Index {
    // `hs_pubkey` delivered the Event: read its Resource from there, not from the
    // Homeserver the User's Homeserver record names.
    async fn handle(&self, event: &FeedEvent, hs_pubkey: &PublicKey) -> Result<(), IndexError> {
        match self.index(event.event_type, event.uri(), hs_pubkey).await {
            // `Ok` moves past the Event: here, also past one that can never be indexed.
            Err(error) if error.is_permanent() => Ok(()),
            // An error asks for the Event again: the next Run reads this Batch again.
            result => result,
        }
    }
}

let consumer = Watcher::feed(WatcherClient::mainnet()?, hs_pubkey)
    .handler(Index::default())
    .build()?;

let outcome = consumer.run(EventCursor::new(stored_cursor)).await?;
// Store `outcome.checkpoint`, and start the next Run from it.
```

## Quick start: a Stream consumer

A Stream consumer reads the Event streams (`/events-stream`) of chosen User pubkeys on one
Homeserver, with one Cursor per User pubkey. It is built once, and each Run is given its users.

```rust,ignore
use std::time::Duration;
use pubky::PublicKey;
use pubky_watcher::{EventHandler, StreamEvent, Watcher, WatcherClient};

#[async_trait::async_trait]
impl EventHandler<StreamEvent, IndexError> for Index {
    async fn handle(&self, event: &StreamEvent, hs_pubkey: &PublicKey) -> Result<(), IndexError> {
        // The same choice: `Ok` moves that user's Checkpoint past the Event, and an error
        // keeps that user at it, while the other users are read as before.
        self.index(event.event_type, event.uri(), hs_pubkey).await
    }
}

let consumer = Watcher::stream(WatcherClient::mainnet()?, hs_pubkey)
    .handler(Index::default())
    .budget(Duration::from_secs(8 * 60)) // optional: no Budget unless set
    .shutdown(shutdown_rx) // optional: a `tokio::sync::watch::Receiver<bool>`
    .build()?;

// `users` is a `Vec<(PublicKey, EventCursor)>`, from your Cursor store.
let outcome = consumer.run(users).await?;
// Store `outcome.checkpoints`, and give the next Run `outcome.next_users()`.
// `outcome.failures` and `outcome.stopped` say what went wrong, and for which user.
```

## What a Run guarantees

- **Each call of a Consumer makes one Run**: unless it fails, it returns a Checkpoint, the
  Cursor to store. A Stream consumer returns one per User pubkey.
- **It never skips an Event**: no Checkpoint moves past an Event your Handler did not handle.
  Each Consumer does pass over what it cannot read as an Event: a Feed consumer an Event line
  that is not `PUT <uri>` or `DEL <uri>`, a Stream consumer a stream event the SDK cannot
  read. See [`EventHandler::handle`](src/handler.rs).
- **Shutdown loses nothing**: a Run stopped by its shutdown signal returns `Ok` and a
  Checkpoint that may still be stored, and a Handler call is never cut short.
- **An idle Homeserver is cheap**: it answers no Events, and the Checkpoint is the Cursor the
  Run started from.
- **A hostile or broken Homeserver cannot move you backwards**: an answer that breaks the rules
  of its Events feed or Event stream is a Protocol violation, and none of its Events is handled.
- **It does not check whose Events a Homeserver lists**: a Feed consumer hands your Handler
  every Event the feed lists, and a hostile Homeserver can list another user's URI. Check each
  user's Homeserver record in your Handler: see [`EventHandler::handle`](src/handler.rs).
- **Misconfiguration fails in `build()`**: it returns a `ConfigError`.
- **A Feed consumer's Run fails as a whole**: a failed Read, a Protocol violation, a Handler
  error or a panic fails it, with a `WatcherError`.
- **A Stream consumer's Run returns every Checkpoint**: a user's failure ends that user's
  Batch only, the Homeserver's stops the Run, and either way the Run returns `Ok`.

## Examples

See [`examples/`](examples/README.md): one per Consumer, and two for your own `Run` under a
`Cycle`, over an Events feed and over Event streams.

## Reference

The crate's rustdoc (`cargo doc -p pubky-watcher --no-deps --open`) and its examples hold:

| Topic | Where |
|---|---|
| Catching up, and backing off a Homeserver that stopped a Run | The loops of the [`feed_consumer`](examples/feed_consumer.rs) and [`stream_consumer`](examples/stream_consumer.rs) examples |
| A Consumer never skips an Event | [`EventHandler::handle`](src/handler.rs) |
| Which failure belongs to whom | [`StreamOutcome`](src/consumers/stream_consumer.rs) |
| The Client and its four Reads | [`WatcherClient`](src/client/watcher_client.rs) |
| Your own `Run` and `Cycle` | The modules [`run`](src/run.rs), [`cycle`](src/cycle.rs), [`retry`](src/retry.rs) and [`protocol`](src/protocol.rs) |

## Versioning

The crate is not published. While it is a member of the Nexus workspace it carries Nexus's
version, which says nothing about its API; its first release is `0.1.0`. Until then its API
changes without a version bump.
Breaking changes so far:

- `Cycle` and `Run` take and return a Homeserver pubkey as a `pubky::PublicKey`, no longer as
  z-base-32 text: `Cycle::homeservers` returns `Vec<PublicKey>`; `Cycle::build_run`,
  `Cycle::should_skip` and `Cycle::record_turn` take `&PublicKey`; `Run::hs_pubkey` returns
  `&PublicKey`; `Turn::hs_pubkey` is a `PublicKey`, and `CycleStats::add_turn` takes one.
  Code that formatted `Run::hs_pubkey()` or `Turn::hs_pubkey` with `to_string()`, `{}` or `%`
  still compiles, but now prints `pubky<z32>` where it printed the bare z-base-32 text: use
  `z32()` for text that is stored or compared, and `as_inner()` in a log line.
- `Turn` is `#[non_exhaustive]`: it can no longer be built with a struct literal or
  destructured without `..` outside the crate.
