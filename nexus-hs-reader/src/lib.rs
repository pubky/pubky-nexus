//! # Homeserver reader
//!
//! Reads users' events from their homeservers, one `/events-stream` per user or up to 50 users per
//! request, with no database: the watcher and the Nook share it. What a reader needs to know of its
//! users (who a homeserver serves, where each resumes, whether each is still read there) and what it
//! does with their events are traits ([`key_based`]); the watcher answers them from Neo4j and Redis,
//! the Nook from its users' saved indexes.
//!
//! Moved here from `nexus-watcher` (the homeserver client, the key-based loop and its backoffs) and
//! `nexus-common` (the PKDNS record and [`PubkyClientError`]), which re-export them under their old
//! paths.

mod client_error;
mod event_type;
pub mod homeserver;
mod hs_backoff;
pub mod key_based;
pub mod pkdns;
mod quiet;
mod user_backoff;
mod user_resume;

#[cfg(test)]
mod test_utils;

pub use client_error::{PubkyClientError, PubkyClientResult};
pub use event_type::EventType;
pub use hs_backoff::{
    BackoffConfig, HomeserverBackoff, DEFAULT_INITIAL_BACKOFF_SECS, DEFAULT_MAX_BACKOFF_SECS,
};
pub use quiet::QuietBackoff;
pub use user_backoff::UserNotFoundBackoff;
pub use user_resume::UserResumePoints;

/// OpenTelemetry meter name of the reader's metrics: the watcher's, whose names they keep.
pub(crate) const METER_NAME: &str = "nexus.watcher";
