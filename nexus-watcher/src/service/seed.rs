//! Seeding the graph: before any watcher task runs, the configured keys Nexus does not know yet
//! are ingested, so the first indexing pass already reads them.

use nexus_common::db::kv::RedisError;
use nexus_common::db::GraphError;
use nexus_common::models::error::ModelError;
use nexus_common::models::user::{any_user_exists, IngestOutcome, UserIngestor};
use pubky_social_specs::PubkyId;
use std::collections::HashSet;
use tracing::{debug, error, info};

/// Why seeding stopped the watcher's start.
#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    /// A configured key parses as an id but is not a public key. The config must be fixed.
    #[error("Seed key {key} is invalid: {reason}")]
    InvalidKey { key: String, reason: String },

    /// After seeding, the graph holds no user: there is nothing to index.
    #[error("The graph holds no user after seeding: there is nothing to index")]
    EmptyGraph,

    /// A graph read or write failed.
    #[error("Seeding failed on the graph: {0}")]
    Graph(#[from] GraphError),

    /// A Redis write failed.
    #[error("Seeding failed on Redis: {0}")]
    Redis(#[from] RedisError),
}

/// Ingests `moderation_id`, then each key of `seed` in order, one at a time, then checks that the
/// graph holds a user. A key listed twice is handled once.
///
/// A key already in the graph is skipped without a lookup. A key that publishes no homeserver,
/// names a blacklisted one or whose lookup fails is not written: it is logged at error level and
/// seeding goes on, and the next start tries it again. The log of `moderation_id` adds that
/// takedowns are not applied.
///
/// # Errors
/// - [`SeedError::InvalidKey`] if a key is not a public key
/// - [`SeedError::Graph`] or [`SeedError::Redis`] if a store fails, which stops seeding at that key
/// - [`SeedError::EmptyGraph`] if the graph holds no user once every key is handled
pub async fn seed_graph(
    ingestor: &UserIngestor,
    moderation_id: &PubkyId,
    seed: &[PubkyId],
) -> Result<(), SeedError> {
    let mut seen = HashSet::new();
    let keys = std::iter::once(moderation_id)
        .chain(seed)
        .filter(|key| seen.insert(*key));
    for key in keys {
        let skipped = match ingestor.maybe_ingest_user(key).await {
            Ok(IngestOutcome::AlreadyKnown) => {
                debug!("Seeding: {key} is already in the graph");
                continue;
            }
            Ok(IngestOutcome::Ingested { hs_id }) => {
                info!("Seeded {key} from homeserver {hs_id}");
                continue;
            }
            Ok(IngestOutcome::NoHomeserver) => {
                "it publishes no PKARR record, or its record names no homeserver".to_string()
            }
            Err(e) => skip_reason(key, e)?,
        };
        if key == moderation_id {
            error!("Seeding skipped the moderator {key}: {skipped}. Takedowns are not applied");
        } else {
            error!("Seeding skipped {key}: {skipped}");
        }
    }

    match any_user_exists().await? {
        true => Ok(()),
        false => Err(SeedError::EmptyGraph),
    }
}

/// Why `key` is skipped, or the error that stops seeding.
fn skip_reason(key: &PubkyId, e: ModelError) -> Result<String, SeedError> {
    match e {
        ModelError::HsBlacklisted { hs_id } => Ok(format!("homeserver {hs_id} is blacklisted")),
        ModelError::Generic(reason) => Ok(format!("its PKARR lookup failed: {reason}")),
        // The ingest path raises neither. Such a key is left out, as a failed lookup is.
        ModelError::StaleWrite(reason) | ModelError::UnreadableOutbox(reason) => Ok(reason),
        ModelError::InvalidInput(reason) => Err(SeedError::InvalidKey {
            key: key.to_string(),
            reason,
        }),
        ModelError::GraphOperationFailed(e) => Err(SeedError::Graph(e)),
        ModelError::KvOperationFailed(e) => Err(SeedError::Redis(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::user_hs_resolver::get_user_ids_by_homeserver;
    use nexus_common::db::kv::RedisOps;
    use nexus_common::db::{exec_single_row, queries, PubkyClientError, PubkyClientResult};
    use nexus_common::models::user::{
        user_hs_cursor_key, PkdnsHomeserverResolver, PkdnsRecord, UserDetails, UserHsCursor,
    };
    use nexus_common::types::DynError;
    use nexus_common::utils::test_utils::{random_pubky_id, signed_packet_naming};
    use nexus_common::{StackConfig, StackManager};
    use pubky::{Keypair, PublicKey};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A canonical z-base32 id whose bytes are no Ed25519 curve point.
    const NOT_A_PUBLIC_KEY: &str = "yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyo";

    /// How the mock PKARR answers for one key.
    enum Answer {
        /// This record, or none.
        Record(PkdnsRecord),
        /// The lookup fails.
        Fails,
    }

    impl Answer {
        /// The key's own record, naming `homeserver`.
        fn names(keypair: &Keypair, homeserver: &PubkyId) -> Self {
            Self::Record(PkdnsRecord::Published(signed_packet_naming(
                keypair,
                Some(homeserver),
                1,
            )))
        }
    }

    /// Answers each key as told, and counts the lookups.
    #[derive(Default)]
    struct MockResolver {
        answers: HashMap<String, Answer>,
        lookups: AtomicUsize,
    }

    impl MockResolver {
        fn answering(mut self, key: &PubkyId, answer: Answer) -> Self {
            self.answers.insert(key.to_string(), answer);
            self
        }
    }

    #[async_trait::async_trait]
    impl PkdnsHomeserverResolver for MockResolver {
        async fn resolve_record(&self, user_pk: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            match self.answers.get(&user_pk.z32()) {
                Some(Answer::Record(record)) => Ok(record.clone()),
                None => Ok(PkdnsRecord::Missing),
                Some(Answer::Fails) => Err(PubkyClientError::RequestFailed {
                    message: "dht unreachable".into(),
                }),
            }
        }
    }

    fn new_key() -> (PubkyId, Keypair) {
        let keypair = Keypair::random();
        (PubkyId::from(keypair.public_key()), keypair)
    }

    /// A key whose record names a homeserver is bound to it and has a cursor at 0.
    #[tokio_shared_rt::test(shared)]
    async fn a_key_with_a_record_is_bound_and_gets_a_cursor() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let (key, keypair) = new_key();
        let homeserver = random_pubky_id();
        let resolver =
            MockResolver::default().answering(&key, Answer::names(&keypair, &homeserver));
        let ingestor = UserIngestor::new([], Arc::new(resolver));

        let seeded = seed_graph(&ingestor, &random_pubky_id(), std::slice::from_ref(&key)).await;
        let bound = get_user_ids_by_homeserver(homeserver.as_ref()).await;
        let cursor = UserHsCursor::check_sorted_set_member(
            None,
            &user_hs_cursor_key(key.as_ref()),
            &[homeserver.as_ref()],
        )
        .await;
        exec_single_row(queries::del::delete_user(key.as_ref())).await?;

        seeded?;
        assert_eq!(bound?, [key.to_string()]);
        assert_eq!(cursor?, Some(0));
        Ok(())
    }

    /// A key already in the graph is left as it is, and the resolver is not asked.
    #[tokio_shared_rt::test(shared)]
    async fn a_known_key_is_not_looked_up() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let (key, keypair) = new_key();
        let homeserver = random_pubky_id();
        UserDetails::create_stub_in_graph(&key).await?;
        let before = UserDetails::get_by_id(&key)
            .await?
            .expect("the stub exists");
        let resolver =
            Arc::new(MockResolver::default().answering(&key, Answer::names(&keypair, &homeserver)));
        let ingestor = UserIngestor::new([], resolver.clone());

        let seeded = seed_graph(&ingestor, &key, std::slice::from_ref(&key)).await;
        let bound = get_user_ids_by_homeserver(homeserver.as_ref()).await;
        let stored = UserDetails::get_by_id(&key).await;
        exec_single_row(queries::del::delete_user(key.as_ref())).await?;

        seeded?;
        assert_eq!(resolver.lookups.load(Ordering::SeqCst), 0);
        assert!(bound?.is_empty(), "the known key is not bound");
        let stored = stored?.expect("the known key stays");
        assert_eq!(
            (stored.name, stored.indexed_at),
            (before.name, before.indexed_at)
        );
        Ok(())
    }

    /// A key with no record, one whose homeserver is blacklisted and one whose lookup fails
    /// write no user, and seeding still succeeds.
    #[tokio_shared_rt::test(shared)]
    async fn keys_without_a_usable_homeserver_are_skipped() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let (unpublished, _) = new_key();
        let (blacklisted, blacklisted_keypair) = new_key();
        let (unreachable, _) = new_key();
        let blacklisted_hs = random_pubky_id();
        let resolver = MockResolver::default()
            .answering(&unpublished, Answer::Record(PkdnsRecord::Missing))
            .answering(
                &blacklisted,
                Answer::names(&blacklisted_keypair, &blacklisted_hs),
            )
            .answering(&unreachable, Answer::Fails);
        let ingestor = UserIngestor::new([blacklisted_hs], Arc::new(resolver));
        let keys = [unpublished, blacklisted, unreachable];

        seed_graph(&ingestor, &keys[0], &keys).await?;

        let stored = UserDetails::get_by_ids(&keys).await?;
        assert!(
            stored.iter().all(Option::is_none),
            "no skipped key is written"
        );
        Ok(())
    }

    /// The moderator is ingested like a seed key, and a moderator listed again in `seed` is looked
    /// up once.
    #[tokio_shared_rt::test(shared)]
    async fn the_moderator_is_seeded_once() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let (moderator, keypair) = new_key();
        let homeserver = random_pubky_id();
        let resolver = Arc::new(
            MockResolver::default().answering(&moderator, Answer::names(&keypair, &homeserver)),
        );
        let ingestor = UserIngestor::new([], resolver.clone());

        let seeded = seed_graph(&ingestor, &moderator, std::slice::from_ref(&moderator)).await;
        let bound = get_user_ids_by_homeserver(homeserver.as_ref()).await;
        exec_single_row(queries::del::delete_user(moderator.as_ref())).await?;

        seeded?;
        assert_eq!(resolver.lookups.load(Ordering::SeqCst), 1);
        assert_eq!(bound?, [moderator.to_string()]);
        Ok(())
    }

    /// A key that is format-valid but not a curve point makes seeding fail.
    #[tokio_shared_rt::test(shared)]
    async fn a_key_that_is_no_public_key_fails_seeding() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let key = PubkyId::try_from(NOT_A_PUBLIC_KEY).expect("a canonical id");
        let ingestor = UserIngestor::new([], Arc::new(MockResolver::default()));

        let err = seed_graph(&ingestor, &key, std::slice::from_ref(&key))
            .await
            .expect_err("a key that is no public key must stop seeding");
        assert!(
            matches!(&err, SeedError::InvalidKey { key: k, .. } if *k == key.to_string()),
            "{err:?}"
        );
        Ok(())
    }
}
