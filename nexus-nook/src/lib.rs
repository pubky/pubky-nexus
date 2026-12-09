//! # Nook
//!
//! An always-on indexer for a few people that writes each user's index into their own homeserver, in the
//! saved index format pubky-app reads (version 6). It keeps no database: no Neo4j, no Redis, no content.
//! See `docs/nook.md`.
//!
//! So far the Nook starts, joins the network and checks the homeserver it is given, reads and writes the index format
//! ([`index`]), loads users' indexes into memory with their circles ([`store`]), reads their circles' events
//! ([`reader`]), and saves each index into the user's folder as deltas and folds ([`writer`]). Running the reader and
//! the writer on a schedule comes in the next stage.

pub mod config;
pub mod homeserver;
pub mod index;
pub mod reader;
pub mod store;
pub mod writer;

pub use config::Config;

use anyhow::Context;
use pubky::{Pubky, PubkyHttpClient};
use tracing::{info, warn};

use homeserver::Features;

/// A running Nook.
pub struct Nook {
    config: Config,
    pubky: Pubky,
}

impl Nook {
    /// Joins the network the config names.
    pub fn new(config: Config) -> anyhow::Result<Self> {
        let pubky = if config.net.testnet {
            let mut builder = PubkyHttpClient::builder();
            match &config.net.testnet_host {
                Some(host) => builder.testnet_with_host(host),
                None => builder.testnet(),
            };
            Pubky::with_client(builder.build().context("building the testnet client")?)
        } else {
            Pubky::new().context("building the client")?
        };
        Ok(Self { config, pubky })
    }

    /// Builds a Nook over an existing client, as tests do with a testnet's.
    pub fn with_pubky(config: Config, pubky: Pubky) -> Self {
        Self { config, pubky }
    }

    /// Asks the configured homeserver what it supports, and says what the Nook can't do without.
    pub async fn check_homeserver(&self) -> anyhow::Result<Features> {
        let homeserver = self.config.homeserver_key()?;
        let features = homeserver::features(&self.pubky, &homeserver)
            .await
            .with_context(|| format!("checking homeserver {}", homeserver.z32()))?;
        info!(
            homeserver = %homeserver.z32(),
            features = ?features.all(),
            "Homeserver checked"
        );
        if !features.inbox() {
            warn!("The homeserver has no inbox: strangers' interactions will not reach its users");
        }
        if !features.webdav_locks() {
            warn!("The homeserver has no WebDAV locks: folds would run unlocked");
        }
        Ok(features)
    }

    /// Starts the Nook and runs until Ctrl-C.
    pub async fn run(&self) -> anyhow::Result<()> {
        info!(writer_id = %self.config.writer_id, "Nook starting");
        self.check_homeserver().await?;
        info!("Nook ready; nothing to index until users enroll");
        tokio::signal::ctrl_c()
            .await
            .context("waiting for Ctrl-C")?;
        info!("Nook stopping");
        Ok(())
    }
}
