# RFC: pubky-watcher (a crate that reads Homeserver Events for any Indexer)

> Status: DRAFT, for review. This document is the complete design of the crate as it opens: the
> design part by part (what Nexus has today, what the crate has, why), then how Nexus uses it,
> then what an Indexer must do, then the rollout. Comment inline on the line you disagree with.
> The code is in `pubky/pubky-nexus#1273`; `pubky-watcher/README.md` there is the entry point
> for a developer who has never seen Nexus. The questions put to the team are in that pull
> request's body, under "What this review should settle".
>
> What is asked: approval of this version. Once it is approved, `pubky-watcher` becomes a crate
> of its own, out of the Nexus workspace, and this design is its first release. This version
> describes that base only. What is built on it afterwards is listed in Part D as future work,
> and is not designed here.
>
> Terms used throughout. They are the crate's glossary, and the code, the docs and the log
> texts follow them:
> - **Indexer**: a service that reads Events from Homeservers to build its own queryable view of their data. Nexus is one.
> - **Event**: the fact that a Resource was written (`PUT`) or deleted (`DEL`), as a Homeserver reports it. It names the Resource and never carries its data.
> - **Resource**: the data stored at one path of a Homeserver. It is read separately from the Event, and may be gone by then.
> - **Events feed**: a Homeserver's `/events/`: the Events of every user it hosts, in order, under one Cursor.
> - **Event stream**: a Homeserver's `/events-stream`: the Events of the User pubkeys a reader names, with one Cursor per User pubkey.
> - **Batch**: the Events one read of an Events feed or an Event stream returns.
> - **Cursor**: a position in an Events feed or an Event stream, after which a Read resumes.
> - **Checkpoint**: the Cursor a Run returns, with every Event before it handled. It is the one an Indexer may store.
> - **Client**: the crate's read-only access to the Pubky network. The library it is built on is always "the SDK".
> - **Read**: one of the four things the Client fetches: an Events feed, an Event stream, a Resource, or a Homeserver record.
> - **Homeserver record**: the signed record a User pubkey publishes to name the Homeserver that hosts it.
> - **Handler**: the Indexer's code that gives an Event its meaning.
> - **Consumer**: a ready-made way to consume one Homeserver's Events. It is given a Handler, and each call makes one Run.
> - **Run**: one pass over one Homeserver: Events are read from a Cursor and each is handed to the Handler.
> - **Cycle**: one round over the Homeservers an Indexer follows, one **Turn** each, one after the other.
> - **Budget**: the limit an Indexer sets on how much one Run may do. A Run that reaches it has not failed.
> - **Protocol violation**: an answer from a Homeserver that breaks the rules of its Events feed or Event stream. A **Protocol check** is the function that finds one.
> - **Retry**: handing an Event its Handler failed on back to the Indexer, to be handled again later.
> - **Blob**: a Resource that is raw bytes, such as an image or a video, and not a JSON document. It is read under a larger size cap than a JSON Resource.

This is the first version of `pubky-watcher`: the part of Nexus's watcher that knows nothing
about Nexus, as a crate of its own.

An Indexer reads the same two things from every Homeserver, whatever it builds from them: the
Events, and the Resources they name. How to read them, how much of an answer to accept and when
an answer cannot be trusted do not depend on what the Indexer stores. So that code cannot
belong to one Indexer.

Two things change. The Homeserver reading in `nexus-watcher` moves into a new crate,
`pubky-watcher`, with no Nexus, Neo4j, Redis or OpenTelemetry dependency. And Nexus becomes its
first user: its existing types implement the crate's traits, and the process-global
`PubkyConnector` is replaced by one Client that is built once and passed.

**Where the crate lives.** Today it is a member of the Nexus workspace, with `publish = false`,
so that it can be reviewed next to the code it came from. That is where it is reviewed, not
where it stays. Approving this version is the decision to open it as a crate of its own: its
own repository, and a release that Nexus depends on like any other Indexer would.

**This phase is parity with Nexus.** The crate does what Nexus's watcher does today and nothing
more. It adds no capability, and it changes nothing in what Nexus indexes, stores or serves.
The edges a deployment can still notice (start, config, bounds on a Homeserver's answers, log
texts) are listed in Part C. New capabilities come after the crate is its own, and are listed
in Part D as future work.

The crate brings the Client that reads the Events, the Consumers that hand each Event to the
Indexer's Handler, and the Cycle that goes round every Homeserver the Indexer follows. The
Indexer brings the meaning: what an Event does, where Cursors are kept, and which Homeservers
to follow.

**What this version promises, and what it does not.** It promises a boundary and a set of
guarantees about a Run, listed below, and the public surface of Appendix B as what the first
release, `0.1.0`, publishes.

Until that release the API changes without a version bump. Nothing outside the workspace
depends on it yet, so names and shapes are still free to change, and this review is the cheap
moment to change them. From the release on, a breaking change costs a new minor version of a
`0.x` crate (`0.2.0`), and every Indexer that depends on it has to follow.

It does not promise `1.0`. A `0.x` crate may still break between minor versions, and this
design says nothing about when it stops doing so.

It is also not a watcher service. There is no daemon, no database, no Cursor store, no Retry
queue, no metrics and no configuration in the crate. The first version is a toolkit: an
Indexer writes its own loop around a Consumer, or its own `Run` under a `Cycle`.

**What an Indexer can rely on.** These hold for every Run a Consumer makes:

- Each call of a Consumer makes one Run. Unless it fails, it returns a Checkpoint, the Cursor
  to store. A Stream consumer returns one per User pubkey.
- It never skips an Event. No Checkpoint moves past an Event the Handler did not handle.
- Shutdown loses nothing. A Run stopped by its shutdown signal returns `Ok` and a Checkpoint
  that may still be stored, and a Handler call is never cut short.
- An idle Homeserver is cheap. It answers no Events, and the Checkpoint is the Cursor the Run
  started from.
- A hostile or broken Homeserver cannot move an Indexer backwards. An answer that breaks the
  rules is a Protocol violation, and none of its Events is handled.
- A misconfigured Consumer fails in `build()`, with a `ConfigError`, before any Read.

**The limit, stated plainly.** Delivery is at-least-once. A failed Run is read again from the
same Cursor, so a Handler gets some Events twice, and handling an Event twice must leave the
Indexer as handling it once does. The crate cannot make that true for the Indexer.

"Never skips an Event" has two exceptions, both things that cannot be read as an Event at all.
A Feed consumer passes over an Event line that is not `PUT <uri>` or `DEL <uri>`, and its
Checkpoint moves past the line with the rest of the Batch. A Stream consumer never sees a
stream event the SDK cannot read, because the SDK drops it first and logs it at `error`. That
user's Checkpoint moves past it with the next Event of their Batch.

The second exception can stall a user. A Batch made only of such events holds no Event, so
that user's Checkpoint stays and the next Run reads the same Batch. The user is in neither
`failures` nor `stopped`, and looks caught up on every Run.

Nexus itself does not use the two Consumers. It runs its own `Run`s under the crate's `Cycle`,
because it has its own Retry queue, Cursor store and backoff. The Consumers are used by the
crate's examples and tests only, until a second Indexer exists.

# Part A: Why a crate now

- **A second Indexer has no good option today.** It forks Nexus, or it copies the watcher loop.
  Either way it carries Nexus's databases and models, or it reimplements size caps, shutdown,
  Event line parsing and failure sorting, and every later fix lands in one copy only.
- **On `main` the reading code is tied to Nexus for no reason of its own.** The Homeserver
  client in `nexus-watcher/src/homeserver/` imports `nexus_common` (config, the client result
  type, the PKDNS resolver), `pubky_social_specs::PubkyId`, `opentelemetry` and the watcher's
  meter. None of these is needed to read `/events/`.
- **The SDK client is a process global.** The API and the watcher both read `PubkyConnector`.
  A global cannot be faked per test, and nothing says who built it or with which settings.
- **Every reader should judge a Homeserver's answer the same way.** The rules that stop a
  Homeserver from sending a Cursor backwards, or another user's Events, are security rules.
  Written once and public, each Indexer keeps only its reaction to a violation.
- **It is cheap now.** The crate is unpublished, so no old name is kept as an alias and no
  caller is carried over. After the first release each of these changes is a breaking version.

# Part B: Design, part by part

## B0. Cross-cutting (applies to every part)

- **The boundary: the crate owns the mechanics of reading Events, an Indexer owns their meaning
  and its storage.**

  | `pubky-watcher` | The Indexer (Nexus) |
  |---|---|
  | Building the SDK client and every call on it | What an Event means (the Handlers) |
  | Size caps, the `429` retry of a stream Read | Where Cursors are kept |
  | Sorting a failed Read into an `HsErrorKind` | The Retry queue and each error's retry class |
  | The Protocol checks of a Homeserver's answer | How it reacts to a Protocol violation (metrics, logs) |
  | Waiting for a Run, the order of a Cycle | Which Homeservers to follow, backoff, metrics, config |

  **The test of the boundary is one command.**
  `git grep -nE "nexus_|opentelemetry|neo4j|redis" -- pubky-watcher` matches nothing.
  `nexus-common`, `nexus-watcher` and `nexus-webapi` depend on the crate, never the reverse.

- **The crate builds the SDK client and makes every call on it.** No Nexus crate drives the SDK
  client itself. That is what the extraction is for, so `nexus-common` depending on
  `pubky-watcher` is intended, not a cost.

  Rejected: keeping the PKDNS lookup in `nexus-common` over the SDK. It leaves two places that
  call the network, and a fix lands in one of them.

- **Two paths, and each name has one.** The crate's root holds what an Indexer that uses a
  Consumer names. Four public modules hold what only an Indexer's own `Run` names.

  | You want to consume | Use |
  |---|---|
  | Every user of one Homeserver | A Feed consumer |
  | Chosen users on one Homeserver | A Stream consumer |
  | Several Homeservers | One Consumer per Homeserver, in your own loop; they can share one Handler |
  | With your own Retry queue, backoff or Event | Your own `Run` under a `Cycle` |

  ```text
  pubky-watcher/src/
  ├── client/        # WatcherClient and its four Reads; HsError, HsOp, HsErrorKind
  ├── feed_event.rs  # FeedEvent: one Event of an Events feed
  ├── handler.rs     # EventHandler: what an Indexer implements
  ├── consumers/     # Watcher::feed / Watcher::stream: the two Consumers
  ├── violation.rs   # ProtocolViolation
  ├── run.rs         # pub mod run:      Run, FromEventLine
  ├── cycle.rs       # pub mod cycle:    Cycle, Turn, CycleStats
  ├── retry.rs       # pub mod retry:    RetryableError, RetryQueue
  └── protocol.rs    # pub mod protocol: FeedBatch and the Protocol checks
  ```

- **The Client never writes.** It has no sign-in, no session and no `PUT`. An Indexer reads
  public data, and a crate that cannot write cannot be misused to.

- **A Homeserver is untrusted, so every answer is bounded and checked before it is used.**

  | Answer | Bound |
  |---|---|
  | A JSON Resource | 2 MiB |
  | A blob | the Client's `max_file_size`, 100 MiB by default (the Homeserver's own limit) |
  | The body of an Events feed's Batch | 5 MiB |
  | The Events of a Batch | the `limit` that was asked for |
  | One Event of an Event stream | 64 KiB |
  | A Homeserver's text in an error, a log line or a span | its first 4 KiB |
  | One request, its response body included | 300 s by default, on a Client the builder made |

  A size over its cap fails the Read (`HsErrorKind::TooLarge`). More Event lines than asked for
  in an Events feed's Batch is a Protocol violation. An Event stream is never read past
  `limit`: the Client stops there. On `main` a stream Event has no cap.

  A redirect is not checked. Every Read follows HTTP redirects, as on `main`: neither the
  crate nor the SDK sets a redirect policy.

- **Keys and Cursors are the SDK's types.** A Homeserver pubkey and a User pubkey are a
  `pubky::PublicKey` in every signature, and every Cursor is a `pubky::EventCursor`.

  One field is the exception: `HsError::hs` is z-base-32 text, to keep the error small, and
  for `read_blob_by_record` it holds the blob's User pubkey.

  Rejected: z-base-32 text for a Homeserver, which made every own `Run` keep the key twice.
  Rejected: `u64` for a Cursor in some places until the first release.

- **SDK data types are in the API, SDK error types are not.** `PublicKey`, `EventCursor`,
  `PubkyResource` and `SignedPacket` appear in signatures. `ClientError` and `PkdnsLookupError`
  are opaque, with the SDK's error as their `source()` and nowhere else.

  Rejected: returning `pubky::Error` and pkarr's error, which an SDK upgrade would break.

  The crate re-exports neither `pubky` nor `async-trait`. An Indexer depends on both. A
  re-export of `pubky` is future work (Part D, F3).

- **A key is never printed as `pubky<z32>` by the crate.** A `PublicKey`'s `Display` and `Debug`
  print `pubky<z32>`, which matches no bare z-base-32 text stored or logged elsewhere. A log
  line names a key through `as_inner()`, and text that is stored or compared is `z32()`.

- **Public types that may grow are `#[non_exhaustive]`; `HsErrorKind` is not.** Nexus matches
  `HsErrorKind` exhaustively, so a new kind cannot compile until it is given a retry class.
  That compile error is wanted. `HsOp`, `EventType`, `RunOutcome` and `RunError` are
  exhaustive too.

- **No metrics in the crate.** Nexus counts `watcher.fetch.rejected` from the `HsErrorKind` it
  gets back. Rejected: an OpenTelemetry dependency.

  The crate does log, through `tracing`, under the target `pubky_watcher::…`. A Run has the span
  `watcher.run`, and an Event the span `event.process`, whose two outcome fields follow
  OpenTelemetry's naming (`otel.status_code`, `otel.status_message`) without the dependency.

- **Tokio is the runtime.** A Run is spawned as a task and waited for under a timer, so calling
  one outside a Tokio runtime with its time driver panics. `tokio::sync::watch::Receiver<bool>`
  is the shutdown signal in public signatures, and `Run::event_span` returns a
  `tracing::Span`.

- **Dependencies:** `async-trait`, `bytes`, `futures`, `pubky` (0.19), `reqwest`, `thiserror`,
  `tokio`, `tracing`. No feature flags. `#![warn(missing_docs)]` and
  `#![warn(missing_debug_implementations)]` hold for the whole crate.

## B1. The Client and its four Reads

| | |
|---|---|
| Nexus today | `HomeserverClient` / `PubkyHomeserverClient` in `nexus-watcher/src/homeserver/`, over the global `PubkyConnector`; the PKDNS lookup in `nexus-common` |
| The crate | `WatcherClient`, and one trait per Read |

`WatcherClient` is built once and cloned; clones share the SDK underneath.

```rust
let client = WatcherClient::builder()
    .testnet("localhost")                       // omit for the public network
    .request_timeout(Duration::from_secs(30))
    .max_file_size(10 * (1 << 20))
    .build()?;                                  // Err: ClientError
```

`WatcherClient::mainnet()` and `WatcherClient::testnet(host)` are the builder with its
defaults. `from_pubky` and `from_shared` wrap an SDK the Indexer set up itself, and `sdk()`
gives it back for what the Client does not read. A Client that wraps an SDK keeps that SDK's
request timeout, not the builder's.

| Read | Trait | Method | Reads |
|---|---|---|---|
| Events feed | `FeedReader` | `read_feed(hs_pubkey, cursor, limit)` | The Batch after `cursor`, as the lines the Homeserver sent |
| Event stream | `StreamReader` | `read_stream(hs_pubkey, user_pubkey, cursor, limit, path)` | One user's Batch after `cursor`, as `StreamEvent`s |
| Resource | `ResourceReader` | `read_resource(hs_pubkey, resource)` | The JSON Resource a `PUT` names |
| | | `read_blob(hs_pubkey, resource)` | A blob, from the Homeserver given |
| | | `read_blob_by_record(resource)` | A blob, from the Homeserver its owner's Homeserver record names |
| Homeserver record | `PkdnsLookup` | `lookup_homeserver_record(user_pubkey)` | The signed packet, or `None` when there is no record |

Why each choice:

- **One trait per Read.** A caller, or a test, depends only on the Read it uses. An Indexer's
  test fakes one Read by implementing one trait, with no mock of the whole Client.
- **A Read goes to the Homeserver it is given.** That is the Homeserver that delivered the
  Event, not the one the user's Homeserver record names. The two differ while a user moves
  between Homeservers: the record names the new one, while their Events still arrive from the
  old one, which is the one that holds the Resource. A Read that follows the record gets a 404.
- **Two blob Reads, named at the call site.** `read_blob` reads from the Homeserver that
  delivered the Event. `read_blob_by_record` is for a blob of another user than the Event's,
  which that Homeserver need not host.

  Rejected: `main`'s `Option<&PublicKey>` argument, and a `ReadFrom` enum. Both hide at the call
  site which Homeserver is asked.
- **The PKDNS lookup returns the signed packet, not only the key.** The caller can keep it as
  proof and refuse an older answer that is replayed or lagging (`SignedPacket::more_recent_than`).
  `published_homeserver(&packet)` reads the Homeserver pubkey it names. `None` means no record,
  never an unknown: a DHT or relay failure is a `PkdnsLookupError`.
- **The PKDNS lookup refuses a packet signed by another key**, as a `PkdnsLookupError`, so no
  Indexer has to check the signer. Rejected: leaving that check to each caller, as Nexus did.
- **The Client is built from plain values.** An Indexer passes its own settings without setting
  up the SDK. The crate takes no config type.
- **A rate-limited stream Read is sent again by the Client.** Up to three more times, after 1,
  2 and 3 s. This is the only retry inside the crate. Every other failure is returned.

## B2. Events

Three types, and none of them carries the Resource's data.

- **`EventType`** is `Put` or `Del`. It shares its name with the SDK's `pubky::EventType` on
  purpose, as it is the Homeserver's own word. It drops what the SDK's carries beyond the two.
- **`FeedEvent`** is an Event of an Events feed: an `event_type` and a `uri()`.
- **`StreamEvent`** is an Event of an Event stream. It also carries its `user_pubkey()` and its
  own `cursor`.

**A Feed event's URI is unchecked.** The parser of an Event line rejects only a blank URI. It
checks neither the `pubky://` scheme nor the User pubkey the URI names, because that is the
Indexer's parsing. An Indexer parses it as a `pubky::PubkyResource` before use, which is also
what `read_resource` takes.

**Only the first space separates the Event type from the URI.** Homeservers write a stored
file's name unencoded, and a name may contain spaces.

**An Indexer that needs richer parsing defines its own Event** and implements `FromEventLine`
for it. A line parses to `Parsed(event)`, `Skipped` (well-formed, ignored), or
`Unrecognized { reason }` (logged and passed over). Nexus's `Event` does this.

## B3. The Handler

```rust
#[async_trait::async_trait]
pub trait EventHandler<E, Err>: Send + Sync {
    async fn handle(&self, event: &E, hs_pubkey: &PublicKey) -> Result<(), Err>;
}
```

This is the one trait an Indexer must implement to use a Consumer.

- **The Handler decides when to move past an Event.** `Ok` means handled, and the Checkpoint
  moves past it. An error means "hand it to me again": the next Run does. A Consumer cannot
  tell a failure that will never pass from a store that is down for a minute; the Handler can.
  So `Ok` is also how a Handler moves past an Event it can never handle.
- **A Handler is told the Homeserver that delivered its Event.** One Handler can then serve a
  Consumer per Homeserver, sharing one store behind an `Arc`, and read each Resource from the
  Homeserver that holds it (B1).

  Rejected: a key kept in the Handler, which is wrong for every other Consumer it serves.
- **A Handler's error needs `Display + Debug`, not `std::error::Error`.** `Box<dyn Error>` and
  `anyhow::Error` do not implement `Error`, and both are common Handler errors. The cost:
  `WatcherError::Handler` has no `source()`, so a reporter that walks the chain stops at the
  Handler's message.
- **A Handler call is never cut short by shutdown.** It may be cancelled between two awaits
  only when the caller drops the future of its Run (B7).

## B4. The Feed consumer

```rust
let consumer = Watcher::feed(WatcherClient::mainnet()?, hs_pubkey)
    .handler(Index::default())
    .build()?;

let outcome = consumer.run(EventCursor::new(stored_cursor)).await?;
// Store `outcome.checkpoint`, and start the next Run from it.
```

One Run reads one Batch after the Cursor it is given, checks it, and hands each Event to the
Handler in order. The builder also takes `events_limit` (100 by default) and `shutdown`.

- **The Batch is checked whole before any Event is handled**, with `FeedBatch::check_limit` and
  `FeedBatch::closing_cursor` (B6). A Protocol violation fails the Run, and nothing was handled.
- **A Feed consumer's Run fails as a whole.** A failed Read, a Protocol violation, a Handler
  error or a panic fails it with a `WatcherError`, and it returns no Checkpoint. The next Run,
  from the same Cursor, reads that Batch again.

  An Events feed has one Cursor. So every user the Homeserver hosts waits behind a failing
  Event, and the Handler gets the Events before it in the Batch a second time. This is the
  cost of the feed's shape, not a choice of the crate.
- **`FeedOutcome` is `#[must_use]`.** An Outcome left unused loses its Checkpoint, so it is a
  warning. It holds `checkpoint`, `handled_events` and `completed`.
- **A Run stopped by shutdown returns `completed: false`**, with the Cursor it started from as
  its Checkpoint.
- **A missing Handler does not compile.** The builder is typed on its Handler, and `build()` on
  a builder that was given none is a compile error that names `.handler(..)`.

## B5. The Stream consumer

```rust
let consumer = Watcher::stream(WatcherClient::mainnet()?, hs_pubkey)
    .handler(Index::default())
    .budget(Duration::from_secs(8 * 60)) // optional: no Budget unless set
    .shutdown(shutdown_rx)               // optional
    .build()?;

// `users` is a `Vec<(PublicKey, EventCursor)>`, from the Indexer's Cursor store.
let outcome = consumer.run(users).await?;
// Store `outcome.checkpoints`, and give the next Run `outcome.next_users()`.
```

It is built once, and each Run is given its users. A Run reads one Batch per User pubkey, one
user after the other. The builder also takes `events_limit` and `path` (`/pub/` by default).

- **A failure belongs to whom it hits.** A user's failure ends that user's Batch only, and the
  next user is read. The Homeserver's failure stops the Run. Either way the Run returns `Ok`
  with every Checkpoint, so a plain `?` keeps them.

  | What happened | Belongs to | The Run | Where it is | That user's Checkpoint |
  |---|---|---|---|---|
  | The Homeserver refused the user's Read | the user | ends their Batch | `failures`, as `WatcherError::Homeserver` | the Cursor they were given |
  | The Handler failed on one of the user's Events | the user | ends their Batch | `failures`, as `WatcherError::Handler` | the last Event handled |
  | The Handler panicked | the Indexer | stops | `stopped`, as `StopReason::Panicked` | the last Event handled |
  | The Homeserver is unavailable | the Homeserver | stops | `stopped`, as `StopReason::Homeserver` | the Cursor they were given |
  | A Protocol violation, of any kind | the Homeserver | stops | `stopped`, as `StopReason::Protocol` | the Cursor they were given |
  | The Budget ran out, and users were left | the Indexer | stops | `stopped`, as `StopReason::BudgetSpent` | after their Batch |
  | The shutdown signal | the Indexer | stops | `stopped`, as `StopReason::Shutdown` | the last Event handled |

  "Unavailable" is `HsError::homeserver_unavailable()`: a timeout, a transport failure, a `5xx`
  or a `429` on a Read of the feed or a stream.

  Rejected: treating a `5xx` per user. It sends one more request per user to a Homeserver that
  is already failing.
- **A Handler panic stops the Run and keeps every Checkpoint.** A Handler that panicked may be
  left broken, by a poisoned lock or a half-done write. Rejected: moving on to the next user.
- **Shutdown drops a Read in flight, never a Handler call.** Dropping a Read has no side
  effects. Rejected: `select!` around the Handler.
- **A Budget is opt-in.** It is looked at after each user, so a Run always reads at least one
  user and never cuts a user's Batch short. Rejected: a default Budget of 8 min, which is
  Nexus's number and not every Indexer's.
- **`next_users()` moves the user the Run stopped at to the end.** Users A, B and C, where the
  Run stopped at B, are next read as C, A, B. Without it, a user whose Read stops every Run
  keeps the users after them from ever being read.
- **The Run itself fails in two cases only:** a User pubkey listed twice (`DuplicateUser`,
  refused before any Read), and a panic outside the Handler.

## B6. Protocol checks and Protocol violations

| | |
|---|---|
| Nexus today | The checks are private to the watcher's processors, mixed with Nexus's reaction (rewind guard, metrics, log text) |
| The crate | Public functions that only report a `ProtocolViolation` |

**A Protocol check only reports.** It handles, logs, skips and stops nothing. Every reader then
judges a Homeserver's answer the same way, and each Indexer reacts in its own way. The
Consumers stop; Nexus keeps its rewind guard, metrics and log text; the
`stream_run_under_cycle` example goes on to the next user.

Rejected: the crate copying Nexus's reaction step by step. Rejected: one combined stream check,
which a Run could not take in part.

| Violation | Rule broken | Found by |
|---|---|---|
| `MissingCursor` | A feed Batch with Events closes with a `cursor:` line | `FeedBatch::closing_cursor` |
| `MalformedCursor` | That Cursor is a number | `FeedBatch::closing_cursor` |
| `CursorNotAdvanced` | A Cursor that comes with Events advances past the one before it | `FeedBatch::closing_cursor`, `check_stream_cursors` |
| `CursorMovedWithoutEvents` | A feed Batch with no Events does not move the Cursor | `FeedBatch::closing_cursor` |
| `TooManyEvents` | A Batch holds no more Events than were asked for | `FeedBatch::check_limit`, `check_stream_limit` |
| `UnexpectedUserPubkey` | A user's Event stream holds only that user's Events | `check_stream_user_pubkey` |

A failed status, or a body over its cap, is not a Protocol violation. It is a failed Read, an
`HsError`.

`ProtocolViolation` is about 392 bytes, because its `PublicKey` fields stay inline and unboxed.
A caller's own function that returns it trips clippy's `result_large_err`. The type's docs say
so.

Appendix A states the rules in full.

## B7. Your own Run

| | |
|---|---|
| Nexus today | `TEventProcessor`, which names `RetryScheduler` and `EventProcessorError` |
| The crate | `run::Run<E, Err>`, generic over the Indexer's Event and error |

An Indexer writes its own `Run` when a Consumer is not enough: its own Cursor store, its own
Event, Retry, or many Homeservers under a `Cycle`. It implements `run_internal` (the pass),
`handle` (the Handler call), `instance_name` and `hs_pubkey`. The rest are hooks with defaults:
`should_handle_event`, `handle_error`, `event_span`, `slow_run_threshold`.

- **A Run is waited for, logged when slow, and stops itself at its Budget.** A Run that takes
  longer than its slow threshold (1 h by default) is logged, again after each further
  threshold, and still waited for. The crate never stops it, so the next Run cannot start next
  to it. These are Nexus's semantics today, and the crate must not change them.

  Rejected: a hard timeout that aborts a Run. An aborted Run loses its Checkpoints, and the
  work it did is done again.
- **A spent Budget is not a failure.** `run_internal` returns `RunOutcome::BudgetSpent`, the Run
  keeps the Cursors it reached, and nothing goes to a Retry. `Run::run` still returns it as an
  `Err`, `RunError::BudgetSpent`, where a Stream consumer returns `Ok`.
- **Dropping a Run's future aborts its task.** Otherwise the task goes on, and the next Run
  from the same Cursors could hand the same Events to the Handler from two tasks. Rejected:
  documenting it only. On `main` the task goes on.
- **The default `handle_error` fails fast.** A simple Indexer needs no Retry. A Run that sets
  failed Events aside overrides it (B9).
- **A panic is caught and reported**, as `RunError::Panicked`, only when panics unwind. Under
  `panic = "abort"` the process ends.

## B8. The Cycle

| | |
|---|---|
| Nexus today | `TEventProcessorRunner`, which builds a `TEventProcessor`, names a Homeserver by its z-base-32 text and reports Nexus's own status type |
| The crate | `cycle::Cycle<E, Err>`, generic over the Runs' Event and error, with a Homeserver as a `PublicKey` |

A Cycle lists the Homeservers and gives each its Turn, one after the other, so that Runs never
overlap. An Indexer implements `homeservers`, `build_run` and `shutdown_rx`. The hooks are
`should_skip` and `record_turn` (backoff), `run_limit`, and `after_cycle` (logs, metrics).

- **Backoff stays in the Indexer**, behind the two hooks it is behind today. The crate asks `should_skip` before a Turn and tells
  `record_turn` after it. What a backoff is, and how long, is the Indexer's.
- **A Turn records how it ended**: `Ok`, `Error`, `Panic`, `BudgetSpent`, `FailedToBuild` or
  `Skipped`, with its Homeserver and duration, in `CycleStats`. `record_turn` is given that
  status only, not the error a Run failed with.
- **A Consumer does not run under a Cycle.** An Indexer that follows many Homeservers with
  Consumers calls one per Homeserver, in its own loop.

## B9. Retry hooks

**Retry is opt-in, and the queue stays in the Indexer.** The crate sorts a Handler's failure;
the queue, its timing and its limits are the Indexer's.

- `RetryableError`, implemented for the Indexer's error: `should_not_retry_now` (stop the
  Batch), `should_enqueue_for_retry` (worth a Retry at all), `is_missing_dependency`.
- `RetryQueue<E, Err>`, implemented for the Indexer's queue: `queue_missing_dependency` and
  `queue_transient_failure`, so the two can be scheduled differently.
- `dispatch_retryable_error`, called from an overridden `Run::handle_error`.

A Missing dependency is a failure caused by something the Event refers to that has not been
handled yet. Homeservers share no order, so it is expected, and it is not the same as a
failure that may pass on its own.

Rejected: a Retry queue in the crate. It would need a store, and the crate has none.

A Consumer has no Retry queue. Its Handler returns `Ok` or an error (B3).

## B10. Errors

One typed `thiserror` error per layer. No catch-all variant.

| Error | Says | Returned by |
|---|---|---|
| `ClientError` | The SDK could not build its HTTP or PKARR client. Opaque | `WatcherClient` constructors |
| `HsError { hs, op, kind }` | A Read of a Homeserver failed: which Homeserver, which Read (`HsOp`), why (`HsErrorKind`) | The three Homeserver Reads |
| `PkdnsLookupError` | No DHT node or relay gave a usable answer, or the answer is signed by another key. Opaque | `PkdnsLookup` |
| `ProtocolViolation` | A Homeserver's answer broke a rule | The Protocol checks |
| `ConfigError` | A builder refused to build a Consumer | `build()` |
| `WatcherError<Err>` | A Consumer's Run failed; `Err` is the Handler's own error | `FeedConsumer::run`, `StreamConsumer::run` |
| `RunError<Err>` | An Indexer's own Run did not complete: it failed, panicked, or spent its Budget | `Run::run` |

- **`HsError` is the crate's Homeserver error, unchanged in what it carries.** It already holds
  the kinds Nexus chooses its retry classes from. Rejected: a new client error type.
- **`HsErrorKind` sorts a failure once**: `NotFound`, `RateLimited`, `ServerError`, `Rejected`,
  `Timeout`, `Transport`, `TooLarge`, `Sdk`, `Malformed`. An Indexer chooses its own Retry
  policy by the kind.
- **`homeserver_unavailable()` answers "back this Homeserver off?"** It looks at which Read
  failed before the kind. A failed Read of a Resource or a blob is always `false`, whatever its
  kind: it is one Event's failure.

## B11. What is not in the crate

A database. A Cursor store. A Retry queue. A universal Event model. A backoff policy.
Blacklists. The lookup of which Homeserver hosts a user, kept and refreshed. Metrics.
Configuration. A standalone daemon.

Each of these varies between Indexers. Moving one into the crate recreates the coupling the
crate removes. More code is extracted only when it has a real second user.

Two of them may come back later as parts an Indexer opts into, never as defaults: the lookup of
a user's Homeserver (Part D, F1) and a store (Part D, F2).

# Part C: Nexus as the first user

Nexus plugs its existing types into the crate's traits. None of them is renamed.

```text
HsEventProcessor, KeyBasedEventProcessor               impl Run<Event, EventProcessorError>
HsEventProcessorRunner, KeyBasedEventProcessorRunner   impl Cycle<Event, EventProcessorError>
DefaultEventHandler                                    impl EventHandler<Event, EventProcessorError>
Event                                                  impl FromEventLine
EventProcessorError                                    impl RetryableError   (today's retry classes)
QueueFrom (over RetryScheduler)                        impl RetryQueue
```

Nexus checks Homeserver answers with the crate's Protocol checks
(`FeedBatch::closing_cursor`, `check_stream_cursors`, `check_stream_user_pubkey`) and keeps its
own reaction to them.

## One client, built and passed

```diff
 nexusd start
-  PubkyConnector::initialise([stack.net])      # global, read by the API and the watcher
+  client = build_pubky_client([stack.net])     # a WatcherClient, built by the crate
+  api(client.clone())                          # clones share the SDK client
+  watcher(client)                              # sets [watcher] max_file_size on its clone
```

`PubkyConnector` appears nowhere in the workspace afterwards. `PubkyClientError` is split by
owner: the crate's `ClientError` for the build, `PkdnsLookupError` for lookups, and
`HsRequestError` in `nexus-watcher` for the Homeserver request classes.

## What does not change

No graph label, Redis key, Cursor or API response changes. The retry classes are today's.
Rolling back is a code revert.

## Behaviour that changes

The full list, with the "before" of each line, is in the body of `pubky/pubky-nexus#1273`. The
ones a deployment can notice:

- **`nexusd` and `nexusd api` do not start when the Pubky client cannot be built.** Before, the
  API started, logged a warning and failed every ingest request. An API that starts and fails
  every request hides the fault. The build makes no network call, so it fails only for a local
  reason.
- **`[watcher] homeserver` that is not a key fails the config load.** Before, the config loaded
  and the run failed later.
- **An Event of an Event stream over 64 KiB fails that user's Read.** The user is skipped for
  the Run and their Cursor stays. Before, a stream Event had no cap.
- **Dropping a Run's future stops its task.** Nexus drops no Run in production.
- **An external Homeserver whose graph id is not a canonical key gets no Turn.** Before, its Run
  failed and it was backed off.
- **Log target, span and texts follow the glossary.** Run, Cycle, retry and client lines log
  under `pubky_watcher::…` (was `nexus_watcher::…`), the span is `watcher.run` (was
  `event_processor.run`), and a failed Read prints `ReadFeed`, `ReadStream`, `ReadResource` or
  `ReadBlob`. A filter, dashboard or alert that matches the old ones stops matching.

# Part C2: Indexer conformance

What an Indexer must do for the guarantees at the top to hold. The crate cannot enforce these.

## Cursors

1. **Store only a Checkpoint.** Never a Cursor read off an Event or a Batch. Start the next Run
   from the stored one.
2. **Bind an Outcome and store its Checkpoint before the next Run.** Both Outcomes are
   `#[must_use]` for this reason.
3. **One Run at a time per Cursor.** Two Runs from the same Cursor hand the same Events to the
   Handler from two tasks.
4. **With a Stream consumer, give the next Run `next_users()`**, or the new list when the
   Indexer's users changed. List no user twice.

## The Handler

5. **Handling an Event twice leaves the Indexer as handling it once does.** Delivery is
   at-least-once.
6. **Return `Ok` for an Event that can never be handled, and an error for one a later Run should
   bring back.** An error on an Events feed holds every user of that Homeserver behind the
   Event until it passes.
7. **Read a `PUT`'s Resource from the `hs_pubkey` the Handler was given**, not from the
   Homeserver the user's Homeserver record names.
8. **A missing Resource is normal.** The Event never carries data, and the Resource may be gone
   by the time it is read. A `DEL` carries nothing to undo with: what to undo comes from the
   Indexer's own store.
9. **Store `hs_pubkey` with an Event that is set aside** in a queue of the Indexer's own. The
   Event does not carry it.
10. **Parse a Feed event's URI, and check that its user's Homeserver record names `hs_pubkey`,
    before use.** Both are the Homeserver's word, unchecked. Return `Ok` for an Event the check
    refuses, `DEL` included.
11. **Write the Handler so that an Event left half-handled is handled whole the next time.** A
    call may be cancelled between two awaits when the caller drops its Run's future.

## Running

12. **End a Run with the shutdown signal, not by dropping its future.** A dropped Run loses its
    Checkpoints.
13. **Back a Homeserver off in your own loop** when a Run fails or stops for the Homeserver's
    reason. `HsError::homeserver_unavailable()` says when. The loops of the `feed_consumer` and
    `stream_consumer` examples show it.
14. **Call a Run inside a Tokio runtime with its time driver.**
15. **In your own `Run`, apply the Protocol checks to a Batch before handling any of its
    Events.** A Consumer does this for you.
16. **Print a key with `z32()` or `as_inner()`**, never with its `Display`, in text that is
    stored, compared or logged.

## What is NOT in this section

Which Homeservers to follow, how to find the one that hosts a user, where Cursors live, how
long a backoff is, and when a failed Event is retried. These are the Indexer's.

# Part D: Rollout

- [ ] **W1** Land `pubky/pubky-nexus#1273`: the crate as a workspace member with
  `publish = false`, Nexus on its traits, `PubkyConnector` removed. CI runs the crate's 143
  tests and 6 doc tests first, before the Docker stack; if they fail, the Nexus suites do not
  run.

- [ ] **W2** Open the crate, once this version is approved: `pubky-watcher` moves to its own
  repository with its own CI, is released as `0.1.0`, and Nexus depends on that release
  instead of a path.

**Acceptance, W1:** the full CI bar green (fmt, clippy with warnings denied, the crate's tests
and doc tests, every Nexus suite), and the boundary command of B0 matching nothing.

**Acceptance, W2:** the crate builds and passes its tests and doc tests outside the Nexus
workspace, and Nexus's suites pass against the release.

**Dependencies:** W2 needs W1 and the approval of this document.

## Future work, after the crate is its own

Not part of this version, and not designed here. W1 and W2 are parity with Nexus, with no new
capability. Each item below is new capability, so each gets its own design before it is built,
and none starts before W2.

- [ ] **F1** Homeserver record lookup for the keys an Indexer passes. Today the crate has the
  single Read (`PkdnsLookup`, one User pubkey, the signed packet back), and finding and keeping
  which Homeserver hosts each user is the Indexer's (B11). F1 adds the step above it: given one
  User pubkey or many, the crate looks up each one's Homeserver record and returns the
  Homeserver that hosts it. With it, an opt-in check on the Feed consumer that hands the
  Handler only the Events of users whose record names the delivering Homeserver (Part C2,
  rule 10).
- [ ] **F2** A persistence layer, possibly behind a feature flag. The base crate keeps no state:
  an Indexer writes its own Cursor store. F2 offers one, so that a simple Indexer does not have
  to. It is opt-in, and an Indexer with its own store, as Nexus has, is not affected.
- [ ] **F3** Re-export the whole `pubky` crate (`pub use pubky;`), so that an Indexer takes the
  SDK's types from the crate (`pubky_watcher::pubky::PublicKey`) and needs no `pubky` version
  line of its own. It waits for the crate's own repository: as a workspace member, one
  workspace line already pins `pubky` for every crate. The crate's API already takes and
  returns `pubky` types, so it adds no coupling, but removing it later is a breaking change.
- [ ] **F4** Read the Event streams of several User pubkeys at once, where they are read one
  after the other today (B5; in Nexus, key-based indexing). One slow user then no longer
  delays every user after them. What holds today for each user is kept: their Events in order,
  and their own Checkpoint.

**Dependencies:** every F item needs W2. F4 needs a decision on what a Homeserver's failure
stops when several Reads are in flight, and on a Handler that is then called from several
tasks at once.

# Appendix A: the Homeserver protocol as the crate reads it (normative)

What the Client sends, what it accepts, and the rules a Protocol check applies. A Homeserver
that answers otherwise is failed or refused as said here.

## A1. The Events feed

Request: `GET https://<hs_pubkey z32>/events/?cursor=<cursor>&limit=<limit>`.

Response: a `text/plain` body of lines.

- A line that starts with `cursor: ` is a cursor line. Its value is what follows the prefix.
  The Homeserver sends it last. The crate finds it wherever it is, and takes the last of
  several.
- Any other line is an Event line: `PUT <uri>` or `DEL <uri>`, split on the first space only.
- An empty body is an idle Homeserver's answer. It closes with the Cursor that was asked.
- The status is checked before the body is read. A non-2xx fails the Read with its status and
  at most 4 KiB of its body; it is never parsed as Event lines.

An Event line that is empty is dropped. One that is not `PUT <uri>` or `DEL <uri>`, or whose
URI is blank, is logged and passed over. Both still count as lines of the Batch: they advance
the Cursor, and they count against the limit.

## A2. The Event stream

Request: `GET /events-stream?user=<user_pubkey>:<cursor>&limit=<limit>&path=<path>` on the
Homeserver, not live. `path` keeps only the Events whose Resource path starts with it; a Stream
consumer refuses to be built with one that does not start with `/`. One request names one User
pubkey.

Response: the Homeserver's stream of Events, read through the SDK. Each Event carries its Event
type, its Resource and its own Cursor.

- A stream event the SDK cannot read (no valid path or Cursor line, a type other than `PUT` or
  `DEL`, a `PUT` without a valid content hash) is dropped by the SDK, which logs it at `error`.
  The crate does not see it. A Batch made only of such events holds no Event, and that user's
  Cursor stays.
- The Client reads at most `limit` Events and stops. When the Homeserver had already sent more,
  the Client logs that at `error`, and the excess is not read.
- A `429` is sent again up to three more times, after 1, 2 and 3 s. The last `429` is returned.
- Whatever fails the response after its headers is a `Transport` failure, except an Event over
  its size cap, which is `TooLarge`.

## A3. The rules

A Batch is checked whole, before any of its Events is handled.

An Events feed's Batch, read after the Cursor `requested` with `limit`:

1. It holds at most `limit` Event lines.
2. Its cursor line, when present, is a number.
3. With Event lines, it has a cursor line, and that Cursor is greater than `requested`.
4. With no Event lines, it has no cursor line, or its Cursor equals `requested`.

An Event stream's Batch for `user_pubkey`, read after `requested` with `limit`, in this order:

1. It holds at most `limit` Events.
2. Each Event's Cursor is greater than the one before it, starting from `requested`.
3. Each Event's Resource is owned by `user_pubkey`.

The first rule broken is the Protocol violation reported.

## A4. Resources and blobs

A Resource is read by its `pubky::PubkyResource`, with the request's host set to the Homeserver
pubkey the Read was given, whatever the user's Homeserver record names. Only
`read_blob_by_record` lets the SDK find the host through the owner's Homeserver record.

A size the Homeserver announces over the cap fails the Read before the body is read. With no
announced size, the body is read up to the cap and the Read fails once it is passed.

## A5. How a failed Read is sorted

| Answer | `HsErrorKind` | `homeserver_unavailable()` on a feed or stream Read |
|---|---|---|
| `404` | `NotFound` | `false` |
| `429` | `RateLimited` | `true` |
| `5xx` | `ServerError` | `true` |
| Any other non-2xx, `408` included | `Rejected` | `false` |
| The request ran past the Client's timeout | `Timeout` | `true` |
| The Homeserver could not be reached, or its response could not be read | `Transport` | `true` |
| A response over its cap | `TooLarge` | `false` |
| The SDK refused the request or could not decode the answer | `Sdk` | `false` |
| A request that could not be built | `Malformed` | `false` |

On a Resource or blob Read it is `false` for every kind.

# Appendix B: the public surface

Every public name of the crate. Everything else in it is private.

```text
pubky_watcher
├── Watcher                                   feed(client, hs_pubkey), stream(client, hs_pubkey)
├── FeedConsumer, FeedConsumerBuilder, FeedOutcome
├── StreamConsumer, StreamConsumerBuilder, StreamOutcome, StopReason
├── EventHandler
├── FeedEvent, StreamEvent, EventType
├── WatcherClient, WatcherClientBuilder
├── FeedReader, StreamReader, ResourceReader, PkdnsLookup, published_homeserver
├── HsError, HsOp, HsErrorKind, ClientError, PkdnsLookupError
├── WatcherError, ConfigError, ProtocolViolation, Missing
├── DEFAULT_EVENTS_LIMIT, DEFAULT_STREAM_PATH, DEFAULT_MAX_FILE_SIZE, DEFAULT_REQUEST_TIMEOUT
├── run        Run, RunOutcome, RunError, FromEventLine, EventLineOutcome,
│              run_on_own_task, SLOW_RUN_THRESHOLD
├── cycle      Cycle, Turn, TurnStatus, CycleStats, CycleReport, turn_status_from_run
├── retry      RetryableError, RetryQueue, dispatch_retryable_error
└── protocol   FeedBatch, CURSOR_PREFIX, check_stream_limit, check_stream_cursors,
               check_stream_user_pubkey
```

Four examples run against the public staging Homeserver: `feed_consumer`, `stream_consumer`,
`run_under_cycle` and `stream_run_under_cycle`.
