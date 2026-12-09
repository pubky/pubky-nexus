use crate::service::utils::processor::MockEventProcessor;
use nexus_common::models::homeserver::Homeserver;
use nexus_common::types::DynError;
use nexus_watcher::errors::EventProcessorError;
use nexus_watcher::events::Event;
use nexus_watcher::service::indexer::NexusEventProcessor;
use nexus_watcher::service::Cycle;
use pubky::PublicKey;
use std::sync::Arc;
use tokio::sync::watch::Receiver;

/// Store processors as concrete MockEventProcessor instances.
/// This allows access to the fields for testing purposes.
pub struct MockEventProcessorRunner {
    /// The event processors to be used by the runner
    pub event_processors: Vec<Arc<MockEventProcessor>>,
    pub monitored_hs_limit: usize,
    pub shutdown_rx: Receiver<bool>,
}

impl MockEventProcessorRunner {
    /// Creates a new instance from the provided event processors
    pub fn new(
        event_processors: Vec<MockEventProcessor>,
        monitored_hs_limit: usize,
        shutdown_rx: Receiver<bool>,
    ) -> Self {
        let arcs: Vec<Arc<MockEventProcessor>> =
            event_processors.into_iter().map(Arc::new).collect();

        Self {
            event_processors: arcs,
            monitored_hs_limit,
            shutdown_rx,
        }
    }
    pub async fn hs_by_priority(&self) -> Result<Vec<String>, DynError> {
        let persisted_hs_ids = Homeserver::get_all_active_from_graph().await?;

        let mut hs_ids = vec![];

        for mock_event_processor in self.event_processors.iter() {
            let hs_id = mock_event_processor.homeserver_id.to_string();
            if persisted_hs_ids.contains(&hs_id) && hs_id != self.primary_homeserver() {
                hs_ids.push(hs_id);
            }
        }

        Ok(hs_ids)
    }

    pub fn primary_homeserver(&self) -> String {
        // Use first mock homeserver ID if available, otherwise fallback to mock constant
        self.event_processors
            .first()
            .map(|s| s.homeserver_id.to_string())
            .unwrap_or("8pinxxgqs41n4aididenw5apqp1urfmzdztr8jt4abrkdn435ewo".into())
    }
}

#[async_trait::async_trait]
impl Cycle<Event, EventProcessorError> for MockEventProcessorRunner {
    type Error = DynError;

    fn shutdown_rx(&self) -> Receiver<bool> {
        self.shutdown_rx.clone()
    }

    /// Returns the event processor for the specified homeserver.
    ///
    /// The mock event processor was pre-built and given to the mock runner on initialization, so this returns a reference to it.
    async fn build_run(&self, hs_pubkey: &PublicKey) -> Result<Arc<NexusEventProcessor>, DynError> {
        let mock_event_processor = self
            .event_processors
            .iter()
            .find(|p| p.hs_pubkey == *hs_pubkey)
            .cloned()
            .ok_or(format!(
                "No MockEventProcessor for HS ID: {}",
                hs_pubkey.z32()
            ))?;

        Ok(mock_event_processor)
    }

    async fn homeservers(&self) -> Result<Vec<PublicKey>, DynError> {
        let hs_ids = self.hs_by_priority().await?;
        let max_index = std::cmp::min(self.monitored_hs_limit, hs_ids.len());
        let hs_pubkeys = hs_ids[..max_index]
            .iter()
            .map(|hs_id| PublicKey::try_from_z32(hs_id))
            .collect::<Result<_, _>>()?;
        Ok(hs_pubkeys)
    }
}
