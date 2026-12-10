//! Seeding the graph: before any watcher task runs, the configured keys Nexus does not know yet
//! are ingested, so the first indexing pass already reads them.

use nexus_common::db::kv::RedisError;
use nexus_common::db::GraphError;
use nexus_common::models::error::ModelError;
use nexus_common::models::user::{any_user_exists, IngestOutcome, UserIngestor};
use pubky_social_specs::PubkyId;
use std::collections::HashSet;
use std::fmt;
use tracing::error;

/// Why seeding stopped the watcher's start.
#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    /// A configured key parses as an id but is not a public key. The config must be fixed.
    #[error("Seed key {key} is invalid: {reason}")]
    InvalidKey { key: String, reason: String },

    /// Ingesting a key raised a stale write or an unreadable outbox, which the ingest path is
    /// not meant to raise.
    #[error("Seeding {key} failed: {reason}")]
    UnexpectedIngestError { key: String, reason: String },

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

/// Why a key was left out of the graph.
enum SkipReason {
    /// The key publishes no record, or its record names no homeserver.
    NoHomeserver,
    /// The key itself is a blacklisted homeserver.
    KeyBlacklisted,
    /// The homeserver the key's record names is blacklisted.
    HomeserverBlacklisted { hs_id: String },
    /// The PKARR lookup failed.
    LookupFailed(String),
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHomeserver => {
                write!(
                    f,
                    "it publishes no PKARR record, or its record names no homeserver"
                )
            }
            Self::KeyBlacklisted => write!(f, "the key is a blacklisted homeserver"),
            Self::HomeserverBlacklisted { hs_id } => write!(f, "homeserver {hs_id} is blacklisted"),
            Self::LookupFailed(reason) => write!(f, "its PKARR lookup failed: {reason}"),
        }
    }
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
/// - [`SeedError::Graph`], [`SeedError::Redis`] or [`SeedError::UnexpectedIngestError`] if
///   ingesting a key fails otherwise, which stops seeding at that key
/// - [`SeedError::EmptyGraph`] if the graph holds no user once every key is handled
pub(crate) async fn seed_graph(
    ingestor: &UserIngestor,
    moderation_id: &PubkyId,
    seed: &[PubkyId],
) -> Result<(), SeedError> {
    let mut seen = HashSet::new();
    let keys = std::iter::once(moderation_id)
        .chain(seed)
        .filter(|key| seen.insert(*key));
    for key in keys {
        // The ingestor logs what it ingested and what it found known.
        let reason = match ingestor.maybe_ingest_user(key).await {
            Ok(IngestOutcome::AlreadyKnown | IngestOutcome::Ingested { .. }) => continue,
            Ok(IngestOutcome::NoHomeserver) => SkipReason::NoHomeserver,
            Err(e) => skip_or_stop(key, e)?,
        };
        if key == moderation_id {
            error!("Seeding skipped the moderator {key}: {reason}. Takedowns are not applied");
        } else {
            error!("Seeding skipped {key}: {reason}");
        }
    }

    if !any_user_exists().await? {
        return Err(SeedError::EmptyGraph);
    }
    Ok(())
}

/// Why `key` is skipped, or the error that stops seeding.
fn skip_or_stop(key: &PubkyId, e: ModelError) -> Result<SkipReason, SeedError> {
    match e {
        ModelError::HsBlacklisted { hs_id } if hs_id == key.as_ref() => {
            Ok(SkipReason::KeyBlacklisted)
        }
        ModelError::HsBlacklisted { hs_id } => Ok(SkipReason::HomeserverBlacklisted { hs_id }),
        ModelError::Generic(reason) => Ok(SkipReason::LookupFailed(reason)),
        ModelError::InvalidInput(reason) => Err(SeedError::InvalidKey {
            key: key.to_string(),
            reason,
        }),
        ModelError::StaleWrite(_) | ModelError::UnreadableOutbox(_) => {
            Err(SeedError::UnexpectedIngestError {
                key: key.to_string(),
                reason: e.to_string(),
            })
        }
        ModelError::GraphOperationFailed(e) => Err(SeedError::Graph(e)),
        ModelError::KvOperationFailed(e) => Err(SeedError::Redis(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::user_hs_resolver::get_user_ids_by_homeserver;
    use crate::service::NexusWatcher;
    use nexus_common::db::kv::RedisOps;
    use nexus_common::db::{
        exec_single_row, queries, PubkyClientError, PubkyClientResult, PubkyConnector,
    };
    use nexus_common::models::user::{
        user_hs_cursor_key, PkdnsHomeserverResolver, PkdnsRecord, UserDetails, UserHsCursor,
    };
    use nexus_common::types::DynError;
    use nexus_common::utils::test_utils::{random_pubky_id, signed_packet_naming};
    use nexus_common::{StackConfig, StackManager, WatcherConfig};
    use pubky::{Keypair, PublicKey};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::watch;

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

    /// The cursor `key` holds for `homeserver`, `None` when it has none.
    async fn cursor_of(key: &PubkyId, homeserver: &PubkyId) -> Result<Option<isize>, DynError> {
        let cursor = UserHsCursor::check_sorted_set_member(
            None,
            &user_hs_cursor_key(key.as_ref()),
            &[homeserver.as_ref()],
        )
        .await?;
        Ok(cursor)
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
        let cursor = cursor_of(&key, &homeserver).await;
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
    /// write no user, and seeding still succeeds. The moderator listed again in `seed` is looked
    /// up once.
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
        let resolver = Arc::new(resolver);
        let ingestor = UserIngestor::new([blacklisted_hs], resolver.clone());
        let keys = [unpublished, blacklisted, unreachable];

        seed_graph(&ingestor, &keys[0], &keys).await?;

        let stored = UserDetails::get_by_ids(&keys).await?;
        assert!(
            stored.iter().all(Option::is_none),
            "no skipped key is written"
        );
        assert_eq!(resolver.lookups.load(Ordering::SeqCst), keys.len());
        Ok(())
    }

    /// The moderator is ingested like a seed key, with an empty `seed`.
    #[tokio_shared_rt::test(shared)]
    async fn the_moderator_is_seeded() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let (moderator, keypair) = new_key();
        let homeserver = random_pubky_id();
        let resolver =
            MockResolver::default().answering(&moderator, Answer::names(&keypair, &homeserver));
        let ingestor = UserIngestor::new([], Arc::new(resolver));

        let seeded = seed_graph(&ingestor, &moderator, &[]).await;
        let bound = get_user_ids_by_homeserver(homeserver.as_ref()).await;
        let cursor = cursor_of(&moderator, &homeserver).await;
        exec_single_row(queries::del::delete_user(moderator.as_ref())).await?;

        seeded?;
        assert_eq!(bound?, [moderator.to_string()]);
        assert_eq!(cursor?, Some(0));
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

    /// Starts the watcher with a moderator that is no public key, so seeding stops at it before
    /// any lookup. With `shutdown_fired`, the shutdown signal fires before the start.
    async fn start_with_an_invalid_moderator(
        shutdown_fired: bool,
    ) -> Result<Result<(), DynError>, DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        PubkyConnector::initialise(Some("localhost"), Duration::from_secs(5)).await?;
        let config = WatcherConfig {
            moderation_id: PubkyId::try_from(NOT_A_PUBLIC_KEY).expect("a canonical id"),
            ..WatcherConfig::default()
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        if shutdown_fired {
            shutdown_tx.send(true)?;
        }

        // Bounded: a start that does not seed runs its tasks until the shutdown signal
        let started = tokio::time::timeout(
            Duration::from_secs(10),
            NexusWatcher::start(shutdown_rx, config),
        )
        .await?;
        Ok(started)
    }

    /// The start seeds the graph before it runs any task, and a seeding error stops it.
    #[tokio_shared_rt::test(shared)]
    async fn a_seeding_error_stops_the_start() -> Result<(), DynError> {
        let err = start_with_an_invalid_moderator(false)
            .await?
            .expect_err("the invalid moderator must stop the start");
        assert!(
            matches!(
                err.downcast_ref::<SeedError>(),
                Some(SeedError::InvalidKey { .. })
            ),
            "{err}"
        );
        Ok(())
    }

    /// A start whose shutdown signal already fired returns before it seeds the graph.
    #[tokio_shared_rt::test(shared)]
    async fn a_fired_shutdown_ends_the_start_before_seeding() -> Result<(), DynError> {
        start_with_an_invalid_moderator(true).await??;
        Ok(())
    }
}
