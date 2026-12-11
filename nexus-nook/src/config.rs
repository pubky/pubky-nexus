//! The Nook's configuration, read from a TOML file (`nook.example.toml` shows every field).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use pubky::PublicKey;
use serde::Deserialize;

use crate::index::is_writer_id;

/// What the Nook needs to start.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The name of the Nook's delta in every user's index folder, `d/<writer_id>`: 1 to 64 of
    /// `A-Z a-z 0-9 _ -`, the saved index format's rule for a writer.
    pub writer_id: String,
    /// Where the Nook keeps its few local files: its key and its users' grant credentials.
    pub data_dir: PathBuf,
    /// The homeserver checked at start, for the features the Nook relies on.
    pub homeserver: String,
    /// Where the enrollment endpoint (`POST /enroll`) listens.
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Save outsiders' posts that the circle's posts reply to or embed, and those inbox pings announce, as pubky-app's
    /// leaf scopes. On by default: pubky-app's loader takes them (pubky-app #3369). Off, inbox pings save nothing.
    #[serde(default = "default_leaves")]
    pub leaves: bool,
    /// Which network to join.
    #[serde(default)]
    pub net: NetConfig,
}

fn default_leaves() -> bool {
    true
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 7878))
}

/// Which Pubky network the Nook joins.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetConfig {
    /// Join a local testnet (its pkarr relay, DHT bootstrap and HTTP relay) instead of mainnet.
    #[serde(default)]
    pub testnet: bool,
    /// The host the testnet runs on, `localhost` when unset.
    pub testnet_host: Option<String>,
}

impl Config {
    /// Reads and checks the config at `path`.
    pub fn from_file(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading the config at {}", path.display()))?;
        Self::from_toml(&text)
    }

    /// Parses and checks a config.
    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        let config: Config = toml::from_str(text).context("parsing the config")?;
        config.check()?;
        Ok(config)
    }

    /// The homeserver checked at start, as a key.
    pub fn homeserver_key(&self) -> anyhow::Result<PublicKey> {
        self.homeserver
            .parse()
            .map_err(|e| anyhow::anyhow!("`homeserver` is not a public key: {e}"))
    }

    fn check(&self) -> anyhow::Result<()> {
        if !is_writer_id(&self.writer_id) {
            bail!(
                "`writer_id` must be 1 to 64 of A-Z a-z 0-9 _ -, got {:?}",
                self.writer_id
            );
        }
        self.homeserver_key()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HS: &str = "8pinxxgqs41n4aididenw5apqp1urfmzdztr8jt4abrkdn435ewo";

    fn config(writer_id: &str, homeserver: &str) -> String {
        format!(
            "writer_id = \"{writer_id}\"\ndata_dir = \"./nook-data\"\nhomeserver = \"{homeserver}\"\n\n[net]\ntestnet = true\n"
        )
    }

    #[test]
    fn reads_the_example_config() {
        let config = Config::from_toml(include_str!("../nook.example.toml")).unwrap();
        assert_eq!(config.writer_id, "nook-local");
        assert!(config.net.testnet);
        assert_eq!(config.homeserver_key().unwrap().z32(), HS);
        assert_eq!(config.listen, default_listen());
    }

    #[test]
    fn refuses_a_writer_id_the_format_does_not_allow() {
        for bad in ["", "nook/1", "nook 1", "nöok", &"n".repeat(65)] {
            assert!(Config::from_toml(&config(bad, HS)).is_err(), "{bad:?}");
        }
        assert!(Config::from_toml(&config(&"n".repeat(64), HS)).is_ok());
    }

    #[test]
    fn refuses_a_homeserver_that_is_not_a_key() {
        assert!(Config::from_toml(&config("nook-local", "not-a-key")).is_err());
    }

    #[test]
    fn refuses_unknown_fields() {
        let text = format!("{}\nextra = 1\n", config("nook-local", HS));
        assert!(Config::from_toml(&text).is_err());
    }
}
