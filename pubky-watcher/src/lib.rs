//! # Pubky Watcher
//!
//! `pubky-watcher` consumes Homeservers' Events for an Indexer. It brings the Client that reads
//! them, the Consumers that hand each Event to the Indexer's Handler, and the Cycle that goes
//! round every Homeserver the Indexer follows. The Indexer brings the meaning: what an Event
//! does, where Cursors are kept, and which Homeservers to follow.
//!
//! Start with a Consumer. The crate's root holds what an Indexer that uses one names:
//!
//! - **The two Consumers.** [`Watcher::feed`] builds a [`FeedConsumer`], which reads a
//!   Homeserver's Events feed, and [`Watcher::stream`] a [`StreamConsumer`], which reads the
//!   Event streams of chosen User pubkeys. Each is given an [`EventHandler`]; each call makes
//!   one Run and returns its Checkpoint, or one per User pubkey: the Cursor an Indexer may
//!   store.
//! - **The Client and its four Reads.** [`WatcherClient`] is the crate's read-only access to
//!   the Pubky network. Each Read is a trait of its own: [`FeedReader`] reads a Homeserver's
//!   Events feed (`/events/`), [`StreamReader`] a User pubkey's Event stream
//!   (`/events-stream`), [`ResourceReader`] the Resource an Event names, and [`PkdnsLookup`]
//!   the Homeserver record a User pubkey publishes. A failed Read of a Homeserver is an
//!   [`HsError`], a failed PKDNS lookup a [`PkdnsLookupError`].
//! - **The Protocol violation.** A [`ProtocolViolation`] is an answer from a Homeserver that
//!   breaks the rules of its Events feed or Event stream. A Consumer handles none of that
//!   answer's Events: a Feed consumer's Run fails with [`WatcherError::Protocol`], and a
//!   Stream consumer's stops with [`StopReason::Protocol`].
//!
//! Write your own Run when a Consumer is not enough. What only an Indexer's own Run names is
//! in four modules:
//!
//! - **[`run`].** [`Run`](run::Run): one pass over one Homeserver, with the Indexer's own
//!   Cursor store, its own Event ([`FromEventLine`](run::FromEventLine)) and a Budget.
//! - **[`cycle`].** [`Cycle`](cycle::Cycle): one round over the Homeservers an Indexer
//!   follows, one Turn each, reported in [`CycleStats`](cycle::CycleStats).
//! - **[`retry`].** The Retry hooks. Opt-in, through
//!   [`RetryableError`](retry::RetryableError), [`RetryQueue`](retry::RetryQueue) and
//!   [`dispatch_retryable_error`](retry::dispatch_retryable_error): the crate sorts a
//!   Handler's failure into a Missing dependency or a Transient failure, and the Indexer owns
//!   the queue and its limits.
//! - **[`protocol`].** The Protocol checks the Consumers apply, for an Indexer's own Run to
//!   apply too.
//!
//! The Client takes a Homeserver pubkey and a User pubkey as a [`pubky::PublicKey`], and every
//! Cursor in the crate is a [`pubky::EventCursor`]: both are types of the SDK. The crate brings
//! no database, no metrics and no configuration with it.
//!
//! A [`pubky::PublicKey`]'s `Display` (`to_string()`, `%pk`, `format!("{pk}")`) and `Debug`
//! print `pubky<z32>`, a form that matches no bare z-base-32 text stored or logged elsewhere.
//! The crate never formats a Homeserver pubkey or a User pubkey that way, and an Indexer should
//! not either: a log line names one through [`as_inner()`](pubky::PublicKey::as_inner), whose
//! `Display` is the bare z-base-32 text, and text that is stored or compared is
//! [`z32()`](pubky::PublicKey::z32). A value that holds one still shows `pubky<z32>` in its
//! `Debug`: the error of a failed Run, which the crate logs with `Debug`, and a [`StopReason`].
//!
//! To parse one, `str::parse` and `TryFrom<&str>` read both forms;
//! [`PublicKey::try_from_z32`](pubky::PublicKey::try_from_z32) and the SDK's `Deserialize`
//! from a text format refuse `pubky<z32>`. All four also read `pk:<z32>` and a URL whose host
//! ends in the key (`https://foo.<z32>/path`): to accept the bare z-base-32 text alone,
//! compare the parsed key's [`z32()`](pubky::PublicKey::z32) with the text.

#![warn(missing_docs)]
#![warn(missing_debug_implementations)]

mod client;
mod consumers;
pub mod cycle;
mod feed_event;
#[cfg(test)]
mod fixtures;
mod handler;
pub mod protocol;
pub mod retry;
pub mod run;
mod violation;

pub use client::{
    published_homeserver, ClientError, EventType, FeedReader, HsError, HsErrorKind, HsOp,
    PkdnsLookup, PkdnsLookupError, ResourceReader, StreamEvent, StreamReader, WatcherClient,
    WatcherClientBuilder, DEFAULT_MAX_FILE_SIZE, DEFAULT_REQUEST_TIMEOUT,
};
pub use consumers::{
    ConfigError, FeedConsumer, FeedConsumerBuilder, FeedOutcome, Missing, StopReason,
    StreamConsumer, StreamConsumerBuilder, StreamOutcome, Watcher, WatcherError,
    DEFAULT_EVENTS_LIMIT, DEFAULT_STREAM_PATH,
};
pub use feed_event::FeedEvent;
pub use handler::EventHandler;
pub use pubky;
pub use violation::ProtocolViolation;
