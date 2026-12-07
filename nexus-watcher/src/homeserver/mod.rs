//! Every call the watcher makes to a homeserver, and every lookup of the homeserver a user
//! publishes, goes through [`HomeserverClient`], built once and shared by all the watcher's
//! loops. The client lives in `nexus-hs-reader`, which the Nook shares; it labels each failure,
//! and the watcher decides what the failure stops (`EventProcessorError::from(HsError)`).

pub use nexus_hs_reader::homeserver::{
    GroupedEvents, HomeserverClient, HsError, HsErrorKind, HsOp, HsStreamEvent,
    PubkyHomeserverClient,
};

#[cfg(test)]
mod classification;
