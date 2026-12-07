//! Every call a key-based reader makes to a homeserver, and every lookup of the homeserver a user
//! publishes, goes through [`HomeserverClient`]. A failure is labelled with the homeserver asked and
//! the call ([`HsError`]); what it stops is the caller's to decide.

mod client;
mod error;
mod fetch;

pub use client::{
    ClientConfig, GroupedEvents, HomeserverClient, HsStreamEvent, PubkyHomeserverClient, UserRead,
    MAX_GROUPED_USERS,
};
pub use error::{HsError, HsErrorKind, HsOp};
pub use fetch::MAX_RESOURCE_SIZE;
