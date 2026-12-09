use std::path::PathBuf;
use std::sync::Arc;

use nexus_common::db::build_pubky_client;
use nexus_common::models::user::{PkdnsHomeserverResolver, UserIngestor};
use nexus_common::{types::DynError, ApiConfig};
use pubky::pkarr::{self, Keypair};

/// UDP port of a local testnet's DHT bootstrap node.
///
/// Same value as `pubky_common::constants::testnet_ports::BOOTSTRAP`, which the `pubky` SDK
/// uses in `testnet_with_host` but does not re-export.
const TESTNET_DHT_BOOTSTRAP_PORT: u16 = 6881;
/// HTTP port of a local testnet's pkarr relay.
///
/// Same value as `pubky_common::constants::testnet_ports::PKARR_RELAY`, which the `pubky` SDK
/// uses in `testnet_with_host` but does not re-export.
const TESTNET_PKARR_RELAY_PORT: u16 = 15411;

/// Returns the default (mainnet) pkarr client builder, or, with a `testnet_host`, one that
/// targets that local testnet as the Pubky SDK client's `testnet_with_host` does.
///
/// In testnet mode the DHT node binds an ephemeral port. Without a port, mainline binds
/// [TESTNET_DHT_BOOTSTRAP_PORT] when it is free, which keeps a testnet started later from
/// binding its bootstrap node.
fn pkarr_client_builder(
    testnet_host: Option<&str>,
) -> Result<pkarr::ClientBuilder, pkarr::errors::InvalidRelayUrl> {
    let mut builder = pkarr::ClientBuilder::default();
    if let Some(host) = testnet_host {
        builder
            .bootstrap(&[format!("{host}:{TESTNET_DHT_BOOTSTRAP_PORT}")])
            .dht(|c| {
                c.port = Some(0);
                c
            })
            .dht_report_policy(pkarr::dht::ReportPolicy::testnet())
            .relays(&[format!("http://{host}:{TESTNET_PKARR_RELAY_PORT}")])?;
    }
    Ok(builder)
}

#[derive(Debug, Clone)]
pub struct ApiContext {
    pub(crate) api_config: ApiConfig,
    pub(crate) keypair: pkarr::Keypair,
    pub(crate) pkarr_client: pkarr::Client,
    /// Ingests unknown users for the ingest-user route, looking their homeservers up on
    /// PKDNS through the API's Pubky client.
    pub(crate) ingestor: Arc<UserIngestor>,
}

pub struct ApiContextBuilder {
    api_config: ApiConfig,
    secret_dir: PathBuf,
    pkarr_builder: Option<pkarr::ClientBuilder>,
    homeserver_resolver: Option<Arc<dyn PkdnsHomeserverResolver>>,
}

impl ApiContextBuilder {
    /// `secret_dir` holds the API's `secret` key file, which is created if missing
    pub fn new(api_config: ApiConfig, secret_dir: PathBuf) -> Self {
        Self {
            api_config,
            secret_dir,
            pkarr_builder: None,
            homeserver_resolver: None,
        }
    }

    /// What the ingest-user route looks homeservers up on PKDNS with, such as the Pubky client
    /// the rest of the process shares. Without one, the context builds its own Pubky client
    /// from the `[stack.net]` settings.
    pub fn homeserver_resolver(mut self, resolver: Arc<dyn PkdnsHomeserverResolver>) -> Self {
        self.homeserver_resolver = Some(resolver);

        self
    }

    pub fn pkarr_builder(mut self, pkarr_builder: pkarr::ClientBuilder) -> Self {
        self.pkarr_builder = Some(pkarr_builder);

        self
    }

    /// Fails when the Pubky client, the pkarr client or the secret key cannot be set up.
    pub fn try_build(&self) -> Result<ApiContext, DynError> {
        // Ensure the dir exists, so a missing secret file can be created in it
        std::fs::create_dir_all(self.secret_dir.clone())?;

        let resolver: Arc<dyn PkdnsHomeserverResolver> = match &self.homeserver_resolver {
            Some(resolver) => Arc::clone(resolver),
            None => Arc::new(build_pubky_client(&self.api_config.stack.net)?),
        };
        let ingestor = UserIngestor::from_config(&self.api_config.stack, resolver);

        // An explicit builder (tests) wins; otherwise follow `[stack.net]`, as the API's Pubky
        // client does, so `testnet = true` keeps the key republisher off mainnet
        let pkarr_builder = match &self.pkarr_builder {
            Some(builder) => builder.clone(),
            None => pkarr_client_builder(self.api_config.stack.net.pubky_client_testnet_host())?,
        };
        let pkarr_client = pkarr_builder.build()?;

        let keypair = self.read_or_create_keypair()?;

        Ok(ApiContext {
            api_config: self.api_config.clone(),
            keypair,
            pkarr_client,
            ingestor: Arc::new(ingestor),
        })
    }

    /// Reads the secret file. Creates a new secret file if it doesn't exist.
    fn read_or_create_keypair(&self) -> Result<Keypair, DynError> {
        let secret_file_path = self.secret_dir.join("secret");

        if !secret_file_path.exists() {
            Keypair::random().write_secret_key_file(&secret_file_path)?;
        }

        let keypair =
            Keypair::from_secret_key_file(&secret_file_path).map_err(|e| e.to_string())?;

        Ok(keypair)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use pubky::pkarr::ResolvePolicy;
    use pubky_testnet::StaticTestnet;

    use super::*;
    use crate::key_republisher::{KeyRepublisher, KeyRepublisherContext};

    /// Builds a client only in testnet mode: a mainnet client starts a DHT node that queries
    /// the public bootstrap nodes, which a unit test must not reach.
    #[test]
    fn pkarr_client_builder_builds_in_both_modes() {
        pkarr_client_builder(None).expect("mainnet builder");
        pkarr_client_builder(Some("localhost"))
            .expect("valid relay url")
            .build()
            .expect("testnet pkarr client builds");
    }

    /// With `[stack.net] testnet = true` and no explicit pkarr builder, the API's key republisher
    /// publishes to the local testnet, not to mainnet.
    ///
    /// The context is built before the testnet starts, as when nexusd starts first: its DHT node
    /// must leave the testnet's fixed bootstrap port free.
    ///
    /// Binds the testnet's fixed ports, so it runs alone (see `.config/nextest.toml`).
    #[tokio::test]
    async fn key_republisher_publishes_to_the_local_testnet() {
        let mut api_config = ApiConfig::default();
        api_config.stack.net.testnet = true;
        let secret_dir = tempfile::tempdir().expect("temp dir");
        let ctx = ApiContextBuilder::new(api_config, secret_dir.path().to_path_buf())
            .try_build()
            .expect("API context builds");

        let testnet = StaticTestnet::start()
            .await
            .expect("the testnet binds its fixed ports");

        let republisher = KeyRepublisher::start(&KeyRepublisherContext {
            public_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            public_pubky_tls_port: 8443,
            pkarr_client: ctx.pkarr_client.clone(),
            keypair: ctx.keypair.clone(),
        })
        .await
        .expect("the first publish reaches the local testnet");

        let resolver = testnet
            .pkarr_client_builder()
            .build()
            .expect("testnet pkarr client builds");
        resolver
            .resolve(&ctx.keypair.public_key(), ResolvePolicy::NetworkOnly)
            .await
            .expect("the API's packet resolves on the local testnet");

        republisher.stop();
    }
}
