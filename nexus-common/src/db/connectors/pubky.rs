use pubky::{Pubky, PubkyHttpClient};
use std::{sync::Arc, time::Duration};
use tokio::sync::OnceCell;
use tracing::debug;

pub use nexus_hs_reader::{PubkyClientError, PubkyClientResult};

static PUBKY_SINGLETON: OnceCell<Arc<Pubky>> = OnceCell::const_new();

pub struct PubkyConnector;

impl PubkyConnector {
    /// Initializes the `Pubky` singleton.
    ///
    /// - For mainnet, pass `None`.
    /// - For testnet, pass `Some(hostname)` (e.g., "localhost" or "homeserver").
    /// - `http_request_timeout` bounds every Pubky HTTP request, including response-body reads.
    pub async fn initialise(
        testnet_host: Option<&str>,
        http_request_timeout: Duration,
    ) -> PubkyClientResult<()> {
        PUBKY_SINGLETON
            .get_or_try_init(|| async {
                let mode = testnet_host
                    .map(|host| format!("testnet with host '{host}'"))
                    .unwrap_or_else(|| "mainnet".to_string());
                debug!(
                    ?http_request_timeout,
                    "Initialising Pubky singleton in {mode} mode"
                );

                // TODO: set pkarr's `minimum_ttl` / `maximum_ttl` and its DHT and relay request
                // timeouts explicitly, as config values; `request_timeout` bounds only the HTTP
                // client, not pkarr.
                let mut client_builder = PubkyHttpClient::builder();
                client_builder.request_timeout(http_request_timeout);

                if let Some(host) = testnet_host {
                    client_builder
                        .testnet_with_host(host)
                        // Force pkarr/mainline DHT to bind an ephemeral local port instead of default behavior
                        // We do this to prevent the client DHT from competing with `StaticTestnet` for port 6881
                        .pkarr(|p| {
                            p.dht(|c| {
                                c.port = Some(0);
                                c
                            })
                        });
                }

                let client = client_builder
                    .build()
                    .map_err(|e| PubkyClientError::from(pubky::Error::from(e)))?;
                Ok(Arc::new(Pubky::with_client(client)))
            })
            .await
            .map(|_| ())
    }
    /// Retrieves the instance of `Pubky`
    pub fn get() -> PubkyClientResult<Arc<Pubky>> {
        PUBKY_SINGLETON
            .get()
            .cloned()
            .ok_or(PubkyClientError::NotInitialized)
    }

    /// Initializes `PUBKY_SINGLETON` with a provided `Pubky` instance.
    ///
    /// # Usage:
    /// - This function is primarily intended for **watcher tests** where a controlled `Pubky` instance
    ///   needs to be injected instead of relying on environment-based initialization
    pub async fn init_from(sdk: Pubky) -> PubkyClientResult<()> {
        PUBKY_SINGLETON
            .get_or_try_init(|| async { Ok(Arc::new(sdk)) })
            .await
            .map(|_| ())
    }
}
