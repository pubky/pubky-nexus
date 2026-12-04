use crate::service::NexusWatcher;
use nexus_common::db::{build_pubky_client, DatabaseConfig};
use nexus_common::types::DynError;
use nexus_common::utils::create_shutdown_rx;
use nexus_common::WatcherConfig;
use nexus_common::{Level, StackManager};
use pubky::PublicKey;
use pubky_watcher::WatcherClient;
use std::path::PathBuf;
use tokio::sync::watch::Receiver;

#[derive(Debug, Default)]
pub struct NexusWatcherBuilder(pub WatcherConfig);

impl NexusWatcherBuilder {
    /// Configures the logging level for the service, determining verbosity and log output
    pub fn log_level(&mut self, log_level: Level) -> &mut Self {
        self.0.stack.log_level = log_level;

        self
    }

    /// Sets the primary homeserver, whose events feed the watcher reads
    pub fn homeserver(&mut self, hs_pubkey: PublicKey) -> &mut Self {
        self.0.homeserver = hs_pubkey;

        self
    }

    /// Sets the directory for storing static files on the server
    pub fn files_path(&mut self, files_path: PathBuf) -> &mut Self {
        self.0.stack.files_path = files_path;

        self
    }

    /// Sets the OpenTelemetry endpoint for tracing and monitoring
    pub fn otlp_endpoint(&mut self, otlp_endpoint: Option<String>) -> &mut Self {
        self.0.stack.otlp.endpoint = otlp_endpoint;

        self
    }

    /// Sets the database configuration, including graph database and Redis settings
    pub fn db(&mut self, db: DatabaseConfig) -> &mut Self {
        self.0.stack.db = db;

        self
    }

    /// Starts the NexusWatcher event loop, with a Pubky client of its own, built from the
    /// `[stack.net]` settings ([`build_pubky_client`]). The watcher fails to start when it
    /// cannot be built.
    ///
    /// Calls [`StackManager::setup`] to initialize the shared infrastructure (logging, metrics, databases).
    /// If the stack was already initialized (e.g. by another builder), verifies the config matches.
    ///
    /// ### Arguments
    ///
    /// - `shutdown_rx`: optional shutdown signal. If none is provided, a default one will be created, listening for Ctrl-C.
    pub async fn start(self, shutdown_rx: Option<Receiver<bool>>) -> Result<(), DynError> {
        self.setup().await?;
        let client = build_pubky_client(&self.0.stack.net)?;
        self.run(shutdown_rx, client).await
    }

    /// Starts the NexusWatcher event loop over `client`, a Pubky client shared with the rest
    /// of the process, which it uses for every homeserver call and PKDNS lookup. The watcher
    /// sets its blob cap on its own copy, which shares the SDK client underneath.
    ///
    /// See [`Self::start`] for the stack setup and `shutdown_rx`.
    pub async fn start_with_client(
        self,
        shutdown_rx: Option<Receiver<bool>>,
        client: WatcherClient,
    ) -> Result<(), DynError> {
        self.setup().await?;
        self.run(shutdown_rx, client).await
    }

    async fn setup(&self) -> Result<(), DynError> {
        StackManager::setup(&self.0.stack).await?;
        // The watcher owns the feature switches: it stores them for every
        // service and brings the shared sets in line with a feature toggled
        // since the last start, before it processes events.
        self.0.features.toggle().await?;
        Ok(())
    }

    async fn run(
        self,
        shutdown_rx: Option<Receiver<bool>>,
        client: WatcherClient,
    ) -> Result<(), DynError> {
        let shutdown_rx = shutdown_rx.unwrap_or_else(create_shutdown_rx);
        NexusWatcher::start(shutdown_rx, self.0, client).await
    }
}
