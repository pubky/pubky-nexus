//! # Nook
//!
//! An always-on indexer for a few people that writes each user's index into their own homeserver, in the
//! saved index format pubky-app reads (version 6). It keeps no database: no Neo4j, no Redis, no content.
//! See `docs/nook.md`.
//!
//! So far the Nook starts, joins the network and checks the homeserver it is given, reads and writes the index format
//! ([`index`]), loads users' indexes into memory with their circles ([`store`]), reads their circles' events
//! ([`reader`]), saves each index into the user's folder as deltas and folds ([`writer`]), and runs both for every
//! user it indexes, holding their indexer lock ([`schedule`]). Users join by approving the Nook's own grant request, and
//! are indexed again after a restart from their stored credentials ([`enroll`]).

pub mod config;
pub mod enroll;
pub mod homeserver;
pub mod inbox;
pub mod index;
pub mod reader;
pub mod schedule;
pub mod store;
pub mod writer;

pub use config::Config;

use std::sync::Arc;

use anyhow::Context;
use nexus_hs_reader::homeserver::PubkyHomeserverClient;
use pubky::{Pubky, PubkyHttpClient};
use tokio::sync::watch;
use tracing::{info, warn};

use enroll::credentials::Credentials;
use enroll::Enroller;
use reader::{NookReader, ReaderOptions};
use schedule::{ScheduleOptions, Scheduler};
use store::{IndexWrites, LoadReport, UserIndex};
use writer::{Writer, WriterError, WriterOptions};

/// How far a user's circle reaches: the people they follow, and the people those follow.
pub const HOPS: u64 = 2;
/// Largest file the reader fetches.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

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

    /// The client the Nook joined the network with.
    pub fn pubky(&self) -> &Pubky {
        &self.pubky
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
        let (mut reader_options, schedule_options) = Indexing::options();
        reader_options.leaves = self.config.leaves;
        let indexing = Arc::new(Indexing::new(
            &self.pubky,
            &self.config.writer_id,
            reader_options,
            schedule_options,
        ));
        let credentials = Credentials::open(&self.config.data_dir)?;
        let enroller = Arc::new(Enroller::new(
            self.pubky.clone(),
            indexing.clone(),
            credentials,
        ));
        let listener = tokio::net::TcpListener::bind(self.config.listen)
            .await
            .with_context(|| format!("listening on {}", self.config.listen))?;
        let (stop, shutdown) = watch::channel(false);
        let running = tokio::spawn({
            let indexing = indexing.clone();
            let shutdown = shutdown.clone();
            async move { indexing.run(shutdown).await }
        });
        let restored = enroller.restore().await?;
        let retrying = tokio::spawn({
            let (enroller, shutdown) = (enroller.clone(), shutdown.clone());
            async move { enroller.run(shutdown).await }
        });
        let serving = tokio::spawn(enroll::http::serve(listener, enroller, shutdown));
        info!(restored, listen = %self.config.listen, "Nook ready");
        tokio::signal::ctrl_c()
            .await
            .context("waiting for Ctrl-C")?;
        info!("Nook stopping");
        let _ = stop.send(true);
        serving
            .await
            .context("the enrollment endpoint")?
            .context("serving the enrollment endpoint")?;
        retrying.await.context("the enrollment retries")?;
        running.await.context("the indexing task")?;
        Ok(())
    }
}

/// The reader and the scheduler, run for every user the Nook indexes.
pub struct Indexing {
    pub reader: Arc<NookReader>,
    pub scheduler: Arc<Scheduler<NookReader>>,
    /// Each user's inbox receiver, which works while the scheduler holds their indexer lock.
    pub inbox: Arc<inbox::Receivers>,
}

impl Indexing {
    /// The Nook's timing: a round every 5 s, and a change near a user written 3 s after it is read, so it reaches
    /// their folder within about 10 s of being written.
    pub fn options() -> (ReaderOptions, ScheduleOptions) {
        (
            ReaderOptions {
                interval: std::time::Duration::from_secs(5),
                ..ReaderOptions::default()
            },
            ScheduleOptions {
                soon: std::time::Duration::from_secs(3),
                ..ScheduleOptions::default()
            },
        )
    }

    pub fn new(
        pubky: &Pubky,
        writer_id: &str,
        reader_options: ReaderOptions,
        schedule_options: ScheduleOptions,
    ) -> Self {
        let client = Arc::new(PubkyHomeserverClient::new(
            Arc::new(pubky.clone()),
            MAX_FILE_BYTES,
        ));
        let reader = Arc::new(NookReader::new(client, reader_options, HOPS));
        let writer = Arc::new(Writer::new(writer_id, WriterOptions::default()));
        let scheduler = Arc::new(Scheduler::new(writer, reader.clone(), schedule_options));
        let inbox = Arc::new(inbox::Receivers::new(reader.clone(), scheduler.clone()));
        Self {
            reader,
            scheduler,
            inbox,
        }
    }

    /// Starts indexing `seed`, whose folder `files` reads and writes: their saved index is loaded, the reader reads
    /// their circle from where it ends, and the scheduler writes it back.
    pub async fn add_user(
        &self,
        seed: &str,
        files: Arc<dyn IndexWrites>,
    ) -> Result<LoadReport, WriterError> {
        let (index, report) = UserIndex::load(files.as_ref(), seed).await;
        // The scheduler first: a change the reader notes for a user the scheduler has no slot for is dropped.
        self.scheduler.add_user(seed, files).await?;
        self.reader.add_user(index).await;
        Ok(report)
    }

    /// Stops indexing `seed`: the scheduler stops writing their folder, and the reader drops their index and the
    /// people only their circle held.
    pub async fn remove_user(&self, seed: &str) {
        self.inbox.stop(seed);
        self.scheduler.remove_user(seed);
        self.reader.remove_user(seed).await;
    }

    /// Reads and writes until `shutdown` turns true. The reader stops first, so the scheduler's last write holds
    /// everything it read.
    pub async fn run(&self, shutdown: watch::Receiver<bool>) {
        let (stop, scheduler_shutdown) = watch::channel(false);
        tokio::join!(
            async {
                self.reader.run(shutdown).await;
                // No ping is handled past here: one not acknowledged is fetched again after a restart.
                self.inbox.stop_all();
                let _ = stop.send(true);
            },
            self.scheduler.run(scheduler_shutdown)
        );
    }
}
