//! The homeserver a user publishes in their PKDNS record. The record and its resolver trait live in
//! `nexus-hs-reader`, which needs no database; the resolver over the shared [`PubkyConnector`] stays here.

pub use nexus_hs_reader::pkdns::{
    pkdns_record_of, PkdnsHomeserverResolver, PkdnsRecord, StoredRecord,
};
use pubky::PublicKey;

use crate::db::{PubkyClientResult, PubkyConnector};

/// Resolver backed by the shared [`PubkyConnector`].
#[derive(Debug, Default, Clone, Copy)]
pub struct PubkyConnectorResolver;

#[async_trait::async_trait]
impl PkdnsHomeserverResolver for PubkyConnectorResolver {
    async fn resolve_record(&self, user_pk: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
        let pubky = PubkyConnector::get()?;
        pkdns_record_of(&pubky, user_pk).await
    }
}
