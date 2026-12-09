//! The [`EventHandler`]: the trait an Indexer implements to give a Consumer
//! ([`Watcher`](crate::Watcher)) its Handler.

use pubky::PublicKey;

/// The Handler: the Indexer's code that gives an Event its meaning, e.g. indexing or storing
/// it.
///
/// A Consumer ([`Watcher`](crate::Watcher)) is given one. What a Consumer does when the
/// Handler fails is in the docs of [`Self::handle`].
///
/// One Handler can serve any number of Consumers, e.g. one per Homeserver the Indexer follows,
/// all sharing one store behind an `Arc`: each call names the Homeserver that delivered its
/// Event.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not the Handler of `{E}` needed here",
    note = "`Missing` means the builder was given no Handler: give it one with `.handler(..)` before `.build()`",
    note = "any other type must implement `EventHandler<{E}, {Err}>`"
)]
#[async_trait::async_trait]
pub trait EventHandler<E, Err>: Send + Sync {
    /// Handles `event`, which `hs_pubkey`'s Events feed or Event stream delivered: the
    /// Homeserver the Consumer was built with. An error is given back as
    /// [`WatcherError::Handler`](crate::WatcherError::Handler): by a
    /// [`FeedConsumer`](crate::FeedConsumer) as its Run's error, by a
    /// [`StreamConsumer`](crate::StreamConsumer) in
    /// [`StreamOutcome::failures`](crate::StreamOutcome::failures).
    ///
    /// # A Consumer never skips an Event
    ///
    /// A Consumer never moves a Checkpoint past an Event the Handler did not handle. When
    /// `handle` returns an error for an Event, the next Run hands it the same Event again:
    ///
    /// - **A Stream consumer keeps that user at the failing Event.** Their Checkpoint stays
    ///   before it, and each Run reads them from there and lists them in
    ///   [`StreamOutcome::failures`](crate::StreamOutcome::failures), until `handle` returns
    ///   `Ok` for the Event. The other users are read as before.
    /// - **A Feed consumer's Run fails and returns no Checkpoint.** The next Run, from the
    ///   same Cursor, reads that Batch again. An Events feed has one Cursor, so every user the
    ///   Homeserver hosts waits behind the failing Event, and the Handler gets the Events
    ///   before it in the Batch a second time: handling an Event twice must leave the Indexer
    ///   as handling it once does.
    ///
    /// Moving past an Event is the Handler's decision. A Consumer cannot tell a Permanent
    /// failure, which will never pass, from a store of the Indexer's that is down for a
    /// minute; the Handler can. `Ok` is how the Handler moves past an Event it chooses to
    /// skip, one it can never handle: the Consumer takes it as handled, the Checkpoint moves
    /// past it, and it counts in `handled_events`. Return an error for an Event a later Run
    /// should hand to the Handler again. A Consumer has no Retry queue to set a failed Event
    /// aside in: see [`retry`](crate::retry).
    ///
    /// What a Consumer cannot read as an Event, it passes over without handing it to the
    /// Handler:
    ///
    /// - **A Feed consumer: an Event line that is no Event.** An empty one, which it drops,
    ///   or one that is not `PUT <uri>` or `DEL <uri>`, which it logs.
    /// - **A Stream consumer: a stream event the SDK cannot read.** The SDK drops it before
    ///   the Consumer sees it: see
    ///   [`StreamOutcome::checkpoints`](crate::StreamOutcome::checkpoints).
    ///
    /// # A Handler panic
    ///
    /// A panic stops a Stream consumer's Run with
    /// [`StopReason::Panicked`](crate::StopReason::Panicked), and the next Run hands the same
    /// Event to the Handler again. It fails a Feed consumer's Run with
    /// [`WatcherError::Panicked`](crate::WatcherError::Panicked), and the next Run reads the
    /// Batch again. Either holds only when panics unwind: under `panic = "abort"` the process
    /// ends.
    ///
    /// # Cancel safety
    ///
    /// A call may be cancelled between two awaits, when the caller drops the future of the
    /// call's Run (see [`run_on_own_task`](crate::run::run_on_own_task#cancel-safety)): the rest
    /// of `handle` does not run, and the Event is handed to the Handler again by a later Run.
    /// Write it so that an Event left half-handled that way is handled whole the next time.
    /// The shutdown signal never cancels a call.
    ///
    /// # The Homeserver to read from
    ///
    /// Read the Resource of a `PUT` Event from `hs_pubkey`, through
    /// [`ResourceReader::read_resource`](crate::ResourceReader::read_resource) or
    /// [`ResourceReader::read_blob`](crate::ResourceReader::read_blob), not from the
    /// Homeserver the User's Homeserver record names. The two differ while a User moves between
    /// Homeservers: the record names the new one, while their Events still arrive from the old
    /// one, which is the one that holds the Resource. A Read that follows the record then gets
    /// a 404.
    ///
    /// A Handler that sets an Event aside to handle it later, in a queue of its own, stores
    /// `hs_pubkey` with it: the Event does not carry it.
    ///
    /// # Whose Events a Homeserver speaks for
    ///
    /// A Homeserver speaks only for the users whose Homeserver record names it, yet a
    /// [`FeedConsumer`](crate::FeedConsumer) hands the Handler every Event its feed lists. A
    /// hostile Homeserver can list another user's URI and serve made-up JSON for it, or a `DEL`
    /// that undoes what the Indexer holds for them.
    ///
    /// Before an Event changes what the Indexer holds for a user, check that the user's record
    /// names `hs_pubkey`, with
    /// [`PkdnsLookup::lookup_homeserver_record`](crate::PkdnsLookup::lookup_homeserver_record)
    /// (which [`WatcherClient`](crate::WatcherClient) implements) and
    /// [`published_homeserver`](crate::published_homeserver), and return `Ok` for an Event the
    /// check refuses. Three choices are the Indexer's:
    ///
    /// - **How long to keep an answer.** Kept too long, a user's old Homeserver still speaks
    ///   for them after a move; never kept, the Events it still delivers after the move are
    ///   refused.
    /// - **A user with no record.** Refused, they drop out; accepted, any Homeserver speaks for
    ///   them.
    /// - **A failed lookup.** An error holds the whole feed behind the Event; `Ok` drops it for
    ///   good.
    ///
    /// A [`StreamConsumer`](crate::StreamConsumer) reads only the users it is given: the check
    /// belongs where the Indexer chooses them.
    async fn handle(&self, event: &E, hs_pubkey: &PublicKey) -> Result<(), Err>;
}
