use std::sync::Arc;

use pubky_social_specs::PubkyId;

use super::{PkdnsHomeserverResolver, StoredRecord};
use crate::models::error::{ModelError, ModelResult};
use crate::models::homeserver::HsBlacklist;
use crate::models::user::{
    set_user_homeserver_from_record, users_exist, UserDetails, UserHsCursor,
};
use crate::StackConfig;

/// Ingests previously-unknown users unless their HS is blacklisted.
#[derive(Clone)]
pub struct UserIngestor {
    hs_blacklist: HsBlacklist,
    /// Looks up the HS a user publishes.
    resolver: Arc<dyn PkdnsHomeserverResolver>,
}

/// Names the blacklist only: the resolver is a trait object.
impl std::fmt::Debug for UserIngestor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserIngestor")
            .field("hs_blacklist", &self.hs_blacklist)
            .finish_non_exhaustive()
    }
}

impl UserIngestor {
    /// Builds an ingestor enforcing the given HS blacklist, looking users' homeservers up
    /// through `resolver`.
    pub fn new(
        external_hs_pk_blacklist: impl IntoIterator<Item = PubkyId>,
        resolver: Arc<dyn PkdnsHomeserverResolver>,
    ) -> Self {
        Self {
            hs_blacklist: HsBlacklist::new(external_hs_pk_blacklist),
            resolver,
        }
    }

    /// Builds an ingestor enforcing `config`'s HS blacklist, looking users' homeservers up
    /// through `resolver`.
    pub fn from_config(config: &StackConfig, resolver: Arc<dyn PkdnsHomeserverResolver>) -> Self {
        Self::new(
            config.net.external_hs_pk_blacklist.iter().cloned(),
            resolver,
        )
    }

    /// Resolves the HS hosting `user_id` and refuses it if blacklisted.
    ///
    /// # Returns
    /// - `Ok(Some(hs_id))` if the user's HS resolved and is not blacklisted
    /// - `Ok(None)` if the user has no published HS or is an HS PK itself
    /// - [`ModelError::HsBlacklisted`] if the resolved HS is blacklisted
    /// - [`ModelError::InvalidInput`] if `user_id` is well-formed but not a public key
    /// - [`ModelError::Generic`] if the lookup itself failed (DHT or network). A failed
    ///   lookup is not "no HS": callers must not proceed as if the HS were known to be clean.
    pub async fn ensure_hs_not_blacklisted(
        &self,
        user_id: &PubkyId,
    ) -> ModelResult<Option<String>> {
        Ok(self
            .resolve_unless_blacklisted(user_id)
            .await?
            .map(|(hs_id, _)| hs_id))
    }

    /// The user's published HS and the record naming it, unless the user's own
    /// key or that HS is blacklisted. `None` when the user publishes no HS.
    async fn resolve_unless_blacklisted(
        &self,
        user_id: &PubkyId,
    ) -> ModelResult<Option<(String, StoredRecord)>> {
        // `user_id` may itself be an HS PK (e.g. a file `src` of the form
        // `pubky://<hs_pk>/...` that addresses the HS directly). The resolver
        // returns no HS for an HS PK, so without this self-check a blacklisted HS
        // used as a direct source would slip through and we'd reach out to it.
        if self.hs_blacklist.is_blacklisted(user_id.as_ref()) {
            return Err(ModelError::HsBlacklisted {
                hs_id: user_id.to_string(),
            });
        }

        // A format-valid id need not be a curve point. That never changes, so it is not retryable.
        let user_pk = user_id.to_public_key().map_err(|e| {
            ModelError::InvalidInput(format!("{user_id} is not a valid public key: {e}"))
        })?;

        let record = self
            .resolver
            .resolve_own_record(&user_pk)
            .await
            .map_err(ModelError::from_generic)?;
        let (Some(stored), Some(hs_pk)) = (record.stored(), record.homeserver()) else {
            return Ok(None);
        };

        let hs_id = hs_pk.to_string();
        if self.hs_blacklist.is_blacklisted(&hs_id) {
            return Err(ModelError::HsBlacklisted { hs_id });
        }

        Ok(Some((hs_id, stored)))
    }

    /// Resolves and persists a previously-unknown user.
    ///
    /// Returns [`ModelError::HsBlacklisted`] if the user's resolved HS is blacklisted.
    #[tracing::instrument(name = "user.ingest", skip_all)]
    pub async fn maybe_ingest_user(&self, user_id: &PubkyId) -> ModelResult<()> {
        let user_id_str = user_id.to_string();
        // Whether the node exists, not whether it reads: one that does not
        // deserialize is still a known user, and must not be looked up and
        // bound to a homeserver again.
        if users_exist(&[&user_id_str]).await? {
            tracing::debug!("Skipping ingestion: the user is already known");
            return Ok(());
        }

        let resolved = self
            .resolve_unless_blacklisted(user_id)
            .await
            .inspect_err(|e| tracing::warn!("Aborting ingestion of {user_id}: {e}"))?;

        let Some((hs_id, record)) = resolved else {
            tracing::warn!("Skipping ingestion: the user has no published HS or is an HS PK");
            return Ok(());
        };

        // Do not add to index, as this would affect the timeline of events for this user.
        // Only create stub graph node for HS-resolver to store user-HS mapping. The write
        // creates and never overwrites: the lookup above takes time, and a profile indexed
        // during it is no longer the unknown user the check saw.
        UserDetails::create_stub_in_graph(user_id)
            .await
            .inspect(|_| tracing::info!("Ingested user {user_id} from HS {hs_id}"))
            .inspect_err(|e| tracing::error!("Failed to ingest user {user_id}: {e}"))?;

        // Bind the user to their HS (HOSTED_BY + resolved_at) from the record just resolved
        set_user_homeserver_from_record(&user_id_str, &hs_id, &record).await?;

        // Seed the user's HS cursor floor (no-op if we're already tracking them).
        UserHsCursor::init(user_id, &hs_id).await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use pubky::{Keypair, PublicKey};

    use super::*;
    use crate::db::{
        exec_single_row, fetch_row_from_graph, graph::Query, queries, PubkyClientResult,
    };
    use crate::models::user::PkdnsRecord;
    use crate::utils::test_utils::{random_pubky_id, signed_packet_naming};
    use crate::{types::DynError, StackConfig, StackManager};

    /// Answers every lookup with `keypair`'s own record naming one homeserver.
    struct SigningResolver {
        keypair: Keypair,
        homeserver: PubkyId,
    }

    #[async_trait::async_trait]
    impl PkdnsHomeserverResolver for SigningResolver {
        async fn resolve_record(&self, _: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
            Ok(PkdnsRecord::Published(signed_packet_naming(
                &self.keypair,
                Some(&self.homeserver),
                7,
            )))
        }
    }

    /// A newly seen user is bound from the record just resolved, which stays on
    /// the edge as the user's own signed packet.
    #[tokio_shared_rt::test(shared)]
    async fn ingested_user_is_bound_from_the_resolved_record() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let user = Keypair::random();
        let user_id = PubkyId::from(user.public_key());
        let homeserver = random_pubky_id();
        let ingestor = UserIngestor::new(
            [],
            Arc::new(SigningResolver {
                keypair: user,
                homeserver: homeserver.clone(),
            }),
        );

        ingestor.maybe_ingest_user(&user_id).await?;

        let query = Query::new(
            "ingested_user_record",
            "MATCH (u:User {id: $user_id})-[r:HOSTED_BY]->(hs:Homeserver)
             RETURN hs.id AS hs_id, r.record AS packet, r.record_ts AS timestamp",
        )
        .param("user_id", user_id.to_string());
        let row = fetch_row_from_graph(query)
            .await?
            .expect("the user is bound");
        assert_eq!(row.get::<String>("hs_id")?, homeserver.to_string());
        let stored = StoredRecord {
            packet: row.get("packet")?,
            timestamp: row.get("timestamp")?,
        };
        assert_eq!(stored.timestamp, 7);
        let packet = stored.verify(&user_id.to_public_key()?)?;
        assert_eq!(
            PkdnsRecord::Published(packet).homeserver(),
            Some(homeserver)
        );

        exec_single_row(queries::del::delete_user(user_id.as_ref())).await?;
        Ok(())
    }

    /// An ingest request for a known user is the one a client repeats, so its line names nobody.
    #[tokio_shared_rt::test(shared)]
    #[tracing_test::traced_test]
    async fn known_user_is_skipped_without_naming_it() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let user_id = random_pubky_id();
        UserDetails::from_pubky(user_id.clone())
            .put_to_graph()
            .await?;
        let ingestor = UserIngestor::new(
            [],
            Arc::new(SigningResolver {
                keypair: Keypair::random(),
                homeserver: random_pubky_id(),
            }),
        );

        let ingested = ingestor.maybe_ingest_user(&user_id).await;
        exec_single_row(queries::del::delete_user(user_id.as_ref())).await?;
        ingested?;

        logs_assert(|lines| skip_line_names_nobody(lines, "already known", &user_id));
        Ok(())
    }

    /// Answers every lookup with no record.
    struct NoRecord;

    #[async_trait::async_trait]
    impl PkdnsHomeserverResolver for NoRecord {
        async fn resolve_record(&self, _: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
            Ok(PkdnsRecord::Missing)
        }
    }

    /// A key with no homeserver stores nothing, so a client can repeat the request at will:
    /// its line names nobody.
    #[tokio_shared_rt::test(shared)]
    #[tracing_test::traced_test]
    async fn user_without_a_homeserver_is_skipped_without_naming_it() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let user_id = random_pubky_id();
        let ingestor = UserIngestor::new([], Arc::new(NoRecord));

        ingestor.maybe_ingest_user(&user_id).await?;

        logs_assert(|lines| skip_line_names_nobody(lines, "no published HS", &user_id));
        Ok(())
    }

    /// The `user.ingest` lines say why the user was skipped, and none of them holds its id.
    fn skip_line_names_nobody(lines: &[&str], reason: &str, user_id: &str) -> Result<(), String> {
        let ingest: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("user.ingest"))
            .collect();
        if !ingest.iter().any(|line| line.contains(reason)) {
            return Err(format!("no line says {reason:?}: {ingest:?}"));
        }
        match ingest.iter().find(|line| line.contains(user_id)) {
            Some(line) => Err(format!("the id is logged in {line}")),
            None => Ok(()),
        }
    }

    /// Indexes `profile` before answering the lookup, as a profile event landing while key
    /// discovery waits for the network does.
    struct ProfileIndexedDuringLookup {
        answer: SigningResolver,
        profile: UserDetails,
        uri: String,
    }

    #[async_trait::async_trait]
    impl PkdnsHomeserverResolver for ProfileIndexedDuringLookup {
        async fn resolve_record(&self, user_pk: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
            self.profile
                .clone()
                .put_profile_to_graph(&self.uri)
                .await
                .expect("the profile is written");
            self.answer.resolve_record(user_pk).await
        }
    }

    /// The user is unknown at the check and has a profile by the time the lookup answers:
    /// the stub write must leave that profile as it is.
    #[tokio_shared_rt::test(shared)]
    async fn profile_indexed_during_the_lookup_survives_the_stub_write() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let user = Keypair::random();
        let user_id = PubkyId::from(user.public_key());
        let profile = UserDetails {
            name: "Indexed during the lookup".to_string(),
            bio: Some("bio".to_string()),
            status: Some("status".to_string()),
            image: Some("image".to_string()),
            indexed_at: 1,
            ..UserDetails::from_pubky(user_id.clone())
        };
        let uri = format!("pubky://{user_id}/pub/pubky.app/profile.json");
        let ingestor = UserIngestor::new(
            [],
            Arc::new(ProfileIndexedDuringLookup {
                answer: SigningResolver {
                    keypair: user,
                    homeserver: random_pubky_id(),
                },
                profile: profile.clone(),
                uri: uri.clone(),
            }),
        );

        // Remove the node before asserting, so a failure cannot leave it in the graph.
        let ingested = ingestor.maybe_ingest_user(&user_id).await;
        let stored = UserDetails::get_by_id(&user_id).await;
        let stored_uri = fetch_row_from_graph(
            Query::new(
                "ingested_user_uri",
                "MATCH (u:User {id: $user_id}) RETURN u.uri AS uri",
            )
            .param("user_id", user_id.to_string()),
        )
        .await;
        exec_single_row(queries::del::delete_user(user_id.as_ref())).await?;
        ingested?;

        let stored = stored?.expect("the node exists");
        assert_eq!(stored.name, profile.name);
        assert_eq!(stored.bio, profile.bio);
        assert_eq!(stored.status, profile.status);
        assert_eq!(stored.image, profile.image);
        assert_eq!(stored.indexed_at, profile.indexed_at);
        let stored_uri: Option<String> = stored_uri?.expect("the node exists").get("uri")?;
        assert_eq!(stored_uri, Some(uri));
        Ok(())
    }

    /// The blacklist check looks the user's homeserver up through the injected resolver.
    #[tokio::test]
    async fn blacklist_check_uses_the_injected_resolver() {
        let blacklisted = random_pubky_id();
        let allowed = random_pubky_id();
        let user = Keypair::random();
        let user_id = PubkyId::from(user.public_key());

        let refusing = UserIngestor::new(
            [blacklisted.clone()],
            Arc::new(SigningResolver {
                keypair: user.clone(),
                homeserver: blacklisted.clone(),
            }),
        );
        let err = refusing
            .ensure_hs_not_blacklisted(&user_id)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ModelError::HsBlacklisted { hs_id } if hs_id == blacklisted.to_string())
        );

        let accepting = UserIngestor::new(
            [blacklisted],
            Arc::new(SigningResolver {
                keypair: user,
                homeserver: allowed.clone(),
            }),
        );
        let hs_id = accepting.ensure_hs_not_blacklisted(&user_id).await.unwrap();
        assert_eq!(hs_id, Some(allowed.to_string()));
    }

    /// A lookup answered with another key's record fails, so the user is not
    /// taken to be hosted where that record points.
    #[tokio::test]
    async fn record_signed_by_another_key_is_refused() {
        let user_id = random_pubky_id();
        let ingestor = UserIngestor::new(
            [],
            Arc::new(SigningResolver {
                keypair: Keypair::random(),
                homeserver: random_pubky_id(),
            }),
        );

        let err = ingestor
            .ensure_hs_not_blacklisted(&user_id)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is signed by"), "{err}");
    }
}
