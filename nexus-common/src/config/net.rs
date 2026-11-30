use std::time::Duration;

use pubky::pkarr;
use pubky_social_specs::PubkyId;
use serde::{de::Error, Deserialize, Deserializer, Serialize};

const DEFAULT_TESTNET_HOST: &str = "localhost";

/// UDP port of a local testnet's DHT bootstrap node.
///
/// Same value as `pubky_common::constants::testnet_ports::BOOTSTRAP`, which the `pubky` SDK
/// uses in `testnet_with_host` but does not re-export.
pub const TESTNET_DHT_BOOTSTRAP_PORT: u16 = 6881;
/// HTTP port of a local testnet's pkarr relay.
///
/// Same value as `pubky_common::constants::testnet_ports::PKARR_RELAY`, which the `pubky` SDK
/// uses in `testnet_with_host` but does not re-export.
pub const TESTNET_PKARR_RELAY_PORT: u16 = 15411;

/// Where a pkarr client finds a local testnet: its DHT bootstrap node and its pkarr relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkarrTestnetEndpoints {
    /// `host:port` of the DHT bootstrap node
    pub bootstrap: String,
    /// URL of the pkarr relay
    pub relay: String,
}
const DEFAULT_PUBKY_HTTP_REQUEST_TIMEOUT_SECS: u64 = 300;

const fn default_pubky_http_request_timeout_secs() -> u64 {
    DEFAULT_PUBKY_HTTP_REQUEST_TIMEOUT_SECS
}

/// Shared Pubky network settings for the Nexus stack (`[stack.net]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetConfig {
    /// When true, the Pubky SDK client targets a local testnet relay at [Self::testnet_host].
    #[serde(default)]
    pub testnet: bool,
    /// Testnet relay hostname (e.g. `"localhost"` or a Docker service name).
    /// Only used when [Self::testnet] is true.
    #[serde(default = "NetConfig::default_testnet_host")]
    pub testnet_host: String,
    /// Total request timeout in seconds for every HTTP request made by the shared Pubky client.
    /// This includes reading the complete response body, so the default accommodates
    /// downloads up to [`crate::DEFAULT_MAX_FILE_SIZE`].
    #[serde(
        default = "default_pubky_http_request_timeout_secs",
        deserialize_with = "deserialize_nonzero_pubky_http_request_timeout_secs"
    )]
    pub pubky_http_request_timeout_secs: u64,
    /// External HS PKs which are forbidden from being indexed.
    #[serde(default)]
    pub external_hs_pk_blacklist: Vec<PubkyId>,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            testnet: false,
            testnet_host: Self::default_testnet_host(),
            pubky_http_request_timeout_secs: DEFAULT_PUBKY_HTTP_REQUEST_TIMEOUT_SECS,
            external_hs_pk_blacklist: Vec::new(),
        }
    }
}

fn deserialize_nonzero_pubky_http_request_timeout_secs<'de, D>(
    deserializer: D,
) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    match u64::deserialize(deserializer)? {
        0 => Err(D::Error::custom(
            "pubky_http_request_timeout_secs must be at least 1 second",
        )),
        timeout => Ok(timeout),
    }
}

impl NetConfig {
    fn default_testnet_host() -> String {
        DEFAULT_TESTNET_HOST.to_string()
    }

    /// Returns the testnet relay hostname for [`PubkyConnector::initialise`]
    pub fn pubky_client_testnet_host(&self) -> Option<&str> {
        self.testnet.then_some(self.testnet_host.as_str())
    }

    /// Returns the local testnet's pkarr endpoints when [Self::testnet] is true, `None` for mainnet.
    ///
    /// These are the endpoints the Pubky SDK client uses in testnet mode (`testnet_with_host`).
    pub fn pkarr_testnet_endpoints(&self) -> Option<PkarrTestnetEndpoints> {
        self.pubky_client_testnet_host()
            .map(|host| PkarrTestnetEndpoints {
                bootstrap: format!("{host}:{TESTNET_DHT_BOOTSTRAP_PORT}"),
                relay: format!("http://{host}:{TESTNET_PKARR_RELAY_PORT}"),
            })
    }

    /// Returns a pkarr client builder for this network: the default (mainnet) builder, or one
    /// that targets the local testnet when [Self::testnet] is true, as the Pubky SDK client does.
    ///
    /// In testnet mode the DHT node binds an ephemeral port. Without a port, mainline binds
    /// [TESTNET_DHT_BOOTSTRAP_PORT] when it is free, which keeps a testnet started later from
    /// binding its bootstrap node.
    pub fn pkarr_client_builder(
        &self,
    ) -> Result<pkarr::ClientBuilder, pkarr::errors::InvalidRelayUrl> {
        let mut builder = pkarr::ClientBuilder::default();
        if let Some(endpoints) = self.pkarr_testnet_endpoints() {
            builder
                .bootstrap(&[endpoints.bootstrap])
                .dht(|c| {
                    c.port = Some(0);
                    c
                })
                .dht_report_policy(pkarr::dht::ReportPolicy::testnet())
                .relays(&[endpoints.relay])?;
        }
        Ok(builder)
    }

    /// Returns the total request deadline used to initialize the shared Pubky client.
    pub fn pubky_client_http_request_timeout(&self) -> Duration {
        Duration::from_secs(self.pubky_http_request_timeout_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkarr_testnet_endpoints_are_none_on_mainnet() {
        assert_eq!(NetConfig::default().pkarr_testnet_endpoints(), None);
    }

    #[test]
    fn pkarr_testnet_endpoints_follow_testnet_host() {
        let net = NetConfig {
            testnet: true,
            testnet_host: "homeserver".to_string(),
            ..NetConfig::default()
        };
        assert_eq!(
            net.pkarr_testnet_endpoints(),
            Some(PkarrTestnetEndpoints {
                bootstrap: "homeserver:6881".to_string(),
                relay: "http://homeserver:15411".to_string(),
            })
        );
    }

    /// Builds a client only in testnet mode: a mainnet client starts a DHT node that queries
    /// the public bootstrap nodes, which a unit test must not reach.
    #[test]
    fn pkarr_client_builder_builds_in_both_modes() {
        NetConfig::default()
            .pkarr_client_builder()
            .expect("mainnet builder");

        let testnet = NetConfig {
            testnet: true,
            ..NetConfig::default()
        };
        testnet
            .pkarr_client_builder()
            .expect("valid relay url")
            .build()
            .expect("testnet pkarr client builds");
    }
}
