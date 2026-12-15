use crate::db::exec_single_row;
use crate::db::fetch_key_from_graph;
use crate::db::queries;
use crate::db::GraphResult;
use pubky_social_specs::PubkyId;

/// A set of homeserver public keys forbidden from indexing and ingestion.
#[derive(Debug, Default, Clone)]
pub struct HsBlacklist(Vec<PubkyId>);

impl HsBlacklist {
    pub fn new(hs_pks: impl IntoIterator<Item = PubkyId>) -> Self {
        Self(hs_pks.into_iter().collect())
    }

    pub fn from_config(config: &crate::StackConfig) -> Self {
        Self::new(config.net.external_hs_pk_blacklist.iter().cloned())
    }

    pub fn is_blacklisted(&self, hs_id: &str) -> bool {
        self.0.iter().any(|pk| pk.as_ref() == hs_id)
    }

    /// The ids of the blacklisted homeservers.
    pub fn ids(&self) -> Vec<String> {
        self.0.iter().map(ToString::to_string).collect()
    }
}

/// A homeserver, known by its public key. It lives in the graph only, as the
/// target of `HOSTED_BY` bindings.
///
/// Redis may still hold a `Homeserver:<pk>` RedisJSON key, `{"id": <pk>, "cursor": <cursor>}`,
/// with the cursor a number or a digit string: the position of the retired `/events/` batch
/// feed. No code writes it any more, and it is not rebuildable. The switch-over migration reads
/// it to seed the per-user cursors of that homeserver's users, then deletes it.
#[derive(Debug)]
pub struct Homeserver {
    pub id: PubkyId,
}

impl Homeserver {
    pub fn new(id: PubkyId) -> Self {
        Homeserver { id }
    }

    /// Stores this homeserver in the graph.
    pub async fn put_to_graph(&self) -> GraphResult<()> {
        let query = queries::put::create_homeserver(&self.id);
        exec_single_row(query).await
    }

    /// Retrieves a homeserver from Neo4j.
    pub async fn get_from_graph(id: &str) -> GraphResult<Option<Homeserver>> {
        let query = queries::get::get_homeserver_by_id(id);

        let maybe_id = fetch_key_from_graph(query, "id").await?;
        let maybe_hs = maybe_id.map(Homeserver::new);

        Ok(maybe_hs)
    }

    /// Returns all HS IDs with at least one active user, ordered by aggregate
    /// hosted trust descending, then by user count. Ties are in no particular
    /// order.
    ///
    /// No caller truncates this list: the users of every homeserver in it are
    /// read, so the order decides nothing. With no seed set configured nothing
    /// carries trust and the order falls through to user count.
    ///
    /// # Returns
    /// A list of active homeserver IDs.
    pub async fn get_all_active_from_graph() -> GraphResult<Vec<String>> {
        let query = queries::get::get_all_homeservers_with_active_users();
        let maybe_hs_ids = fetch_key_from_graph(query, "homeservers_list").await?;
        Ok(maybe_hs_ids.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use pubky::Keypair;
    use pubky_social_specs::PubkyId;

    use crate::{types::DynError, StackConfig, StackManager};

    use super::*;

    #[tokio_shared_rt::test(shared)]
    async fn test_put_to_get_from_graph() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;

        let keys = Keypair::random();
        let id = PubkyId::from(keys.public_key());

        let hs = Homeserver::new(id.clone());
        hs.put_to_graph()
            .await
            .expect("Failed to put homeserver to graph");

        let hs_from_graph = Homeserver::get_from_graph(&id)
            .await
            .ok()
            .flatten()
            .expect("Failed to get homeserver from graph");

        assert_eq!(id, hs_from_graph.id);

        Ok(())
    }
}
