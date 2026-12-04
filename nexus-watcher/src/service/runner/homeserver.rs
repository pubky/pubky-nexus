use super::Cycle;
use crate::errors::EventProcessorError;
use crate::events::retry::RetryScheduler;
use crate::events::{Event, Handler};
use crate::service::indexer::{HsEventProcessor, NexusEventProcessor};
use crate::service::stats::{CycleReport, CycleStats};
use nexus_common::models::homeserver::Homeserver;
use nexus_common::models::user::PkdnsHomeserverResolver;
use nexus_common::types::DynError;
use nexus_common::WatcherConfig;
use pubky::PublicKey;
use pubky_social_specs::PubkyId;
use pubky_watcher::FeedReader;
use std::sync::Arc;
use tokio::sync::watch::Receiver;
use tracing::debug;

pub struct HsEventProcessorRunner {
    /// See [WatcherConfig::events_limit]
    pub limit: u16,

    pub event_handler: Arc<Handler>,
    /// Client the processors this runner builds poll events through
    pub client: Arc<dyn FeedReader>,
    /// PKDNS lookup the processors this runner builds resolve users' homeservers through
    pub resolver: Arc<dyn PkdnsHomeserverResolver>,
    pub shutdown_rx: Receiver<bool>,

    /// See [WatcherConfig::homeserver]
    pub primary_hs_pubkey: PublicKey,

    /// Scheduler shared with every processor this runner builds
    pub retry_scheduler: Arc<RetryScheduler>,
}

impl HsEventProcessorRunner {
    /// Creates a runner configured by `config`, sharing the given client, resolver, handler
    /// and scheduler
    pub fn new(
        config: &WatcherConfig,
        client: Arc<dyn FeedReader>,
        resolver: Arc<dyn PkdnsHomeserverResolver>,
        event_handler: Arc<Handler>,
        retry_scheduler: Arc<RetryScheduler>,
        shutdown_rx: Receiver<bool>,
    ) -> Self {
        Self {
            limit: config.events_limit,
            event_handler,
            client,
            resolver,
            shutdown_rx,
            primary_hs_pubkey: config.homeserver.clone(),
            retry_scheduler,
        }
    }
}

#[async_trait::async_trait]
impl Cycle<Event, EventProcessorError> for HsEventProcessorRunner {
    type Error = DynError;

    fn shutdown_rx(&self) -> Receiver<bool> {
        self.shutdown_rx.clone()
    }

    /// Creates and returns a new event processor instance for the specified homeserver
    async fn build_run(&self, hs_pubkey: &PublicKey) -> Result<Arc<NexusEventProcessor>, DynError> {
        let homeserver = Homeserver::get_by_id(PubkyId::from(hs_pubkey.clone()))
            .await?
            .ok_or("Homeserver not found")?;

        Ok(Arc::new(HsEventProcessor {
            homeserver,
            hs_pubkey: hs_pubkey.clone(),
            limit: self.limit,
            event_handler: self.event_handler.clone(),
            client: self.client.clone(),
            resolver: self.resolver.clone(),
            shutdown_rx: self.shutdown_rx.clone(),
            retry_scheduler: self.retry_scheduler.clone(),
            hs_mapping_cache: Default::default(),
        }))
    }

    async fn homeservers(&self) -> Result<Vec<PublicKey>, DynError> {
        Ok(vec![self.primary_hs_pubkey.clone()])
    }

    async fn after_cycle(&self, stats: CycleStats) -> CycleReport {
        for individual_run_stat in &stats.turns {
            let hs_id = PubkyId::from(individual_run_stat.hs_pubkey.clone());
            let duration = individual_run_stat.duration;
            let status = &individual_run_stat.status;
            debug!(homeserver = %hs_id, ?duration, ?status, "Primary homeserver run completed");
        }

        CycleReport::new(stats)
    }
}
