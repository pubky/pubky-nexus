//! One task per user: each user Nexus reads is read by their own task, whatever the other
//! users and their homeservers do.

mod schedule;
mod task;

pub use schedule::{PollSchedule, PollTiming};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use nexus_common::models::homeserver::{Homeserver, HsBlacklist};
use nexus_common::types::DynError;
use nexus_common::WatcherConfig;
use opentelemetry::global;
use opentelemetry::metrics::{Gauge, Meter};
use pubky::PublicKey;
use pubky_social_specs::PubkyId;
use tokio::sync::watch::Receiver;
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::events::retry::RetryScheduler;
use crate::events::EventHandler;
use crate::homeserver::HomeserverClient;
use crate::service::indexer::UserEventProcessor;
use crate::service::user_hs_resolver;
use crate::METER_NAME;
use task::run_user_task;

/// Metrics of the user tasks, recorded on every [`UserTaskSupervisor::sync`].
///
/// Instruments come from the global meter, so they are no-ops until an
/// `SdkMeterProvider` is installed.
struct UserTaskMetrics {
    /// User tasks the last sync left running, the ones told to stop and still finishing a
    /// read included.
    running: Gauge<u64>,
}

impl UserTaskMetrics {
    /// Builds the instruments from the global meter.
    fn new() -> Self {
        Self::with_meter(global::meter(METER_NAME))
    }

    /// Builds the instruments from an explicit meter, for tests.
    fn with_meter(meter: Meter) -> Self {
        Self {
            running: meter
                .u64_gauge("watcher.user_tasks.running")
                .with_description("User tasks running after the last sync with the graph")
                .build(),
        }
    }
}

/// The user a task reads and the homeserver it reads them from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserTaskKey {
    pub user_id: String,
    pub hs_id: String,
}

struct UserTask {
    /// Tells the task to stop. `None` once it has been told.
    stop_tx: Option<oneshot::Sender<()>>,
    handle: JoinHandle<()>,
}

/// Keeps one task running for every user Nexus reads: a user with a `HOSTED_BY` mapping that
/// is not stale, to a homeserver that is not blacklisted. Every homeserver is read this way;
/// none is read as a whole.
///
/// The users change while the watcher runs: they are ingested, move to another homeserver,
/// or their mapping goes stale. [`Self::sync`] brings the tasks in line with the graph, and
/// is run periodically.
pub struct UserTaskSupervisor {
    /// See [WatcherConfig::key_based_events_limit]
    limit: u16,
    timing: PollTiming,

    /// HS PKs that must never be indexed. Their users get no task.
    hs_blacklist: HsBlacklist,

    client: Arc<dyn HomeserverClient>,
    event_handler: Arc<dyn EventHandler>,
    retry_scheduler: Arc<RetryScheduler>,
    shutdown_rx: Receiver<bool>,

    tasks: Mutex<HashMap<UserTaskKey, UserTask>>,
    metrics: UserTaskMetrics,
}

impl UserTaskSupervisor {
    /// Creates a supervisor configured by `config`, whose tasks share the given client,
    /// handler and scheduler. No task runs before the first [`Self::sync`].
    pub fn new(
        config: &WatcherConfig,
        client: Arc<dyn HomeserverClient>,
        event_handler: Arc<dyn EventHandler>,
        retry_scheduler: Arc<RetryScheduler>,
        shutdown_rx: Receiver<bool>,
    ) -> Self {
        Self {
            limit: config.key_based_events_limit,
            timing: PollTiming::from_config(config),
            hs_blacklist: HsBlacklist::from_config(&config.stack),
            client,
            event_handler,
            retry_scheduler,
            shutdown_rx,
            tasks: Mutex::new(HashMap::new()),
            metrics: UserTaskMetrics::new(),
        }
    }

    /// Brings the running tasks in line with the users the graph says to read:
    ///
    /// - a task that ended is forgotten, and one that panicked is logged (a read that panics
    ///   does not end its task: it counts as a failed read);
    /// - a task whose user is no longer read on its homeserver is told to stop, which it
    ///   does once the read it is in ends;
    /// - a user with no task gets one. A user whose earlier task has not ended yet waits for
    ///   a later sync, so no two tasks ever read one user from one homeserver at once.
    pub async fn sync(&self) -> Result<(), DynError> {
        // Tasks end by themselves at shutdown, and must not be started again.
        if *self.shutdown_rx.borrow() {
            return Ok(());
        }
        let mut users = self.users_to_read().await?;
        let mut tasks = self.tasks.lock().await;

        let ended: Vec<UserTaskKey> = tasks
            .iter()
            .filter(|(_, task)| task.handle.is_finished())
            .map(|(key, _)| key.clone())
            .collect();
        for key in ended {
            let Some(task) = tasks.remove(&key) else {
                continue;
            };
            if let Err(join_error) = task.handle.await {
                error!(
                    user_id = %key.user_id, homeserver = %key.hs_id, error = ?join_error,
                    "User task panicked; the user gets a new task",
                );
            }
        }

        let mut stopped = 0;
        for (key, task) in tasks.iter_mut() {
            if users.contains_key(key) {
                continue;
            }
            if let Some(stop_tx) = task.stop_tx.take() {
                // The task may have ended since it was checked above; then no one is listening.
                let _ = stop_tx.send(());
                stopped += 1;
            }
        }

        users.retain(|key, _| !tasks.contains_key(key));
        let started = users.len();
        for (key, (homeserver_id, user_pk)) in users {
            let task = self.spawn(&key, homeserver_id, user_pk);
            tasks.insert(key, task);
        }

        self.metrics.running.record(tasks.len() as u64, &[]);
        if started + stopped > 0 {
            info!(started, stopped, running = tasks.len(), "User tasks synced");
        }
        Ok(())
    }

    /// The users to read, each with the homeserver they are read from: the users with a
    /// mapping that is not stale to a homeserver that is not blacklisted.
    async fn users_to_read(&self) -> Result<HashMap<UserTaskKey, (PubkyId, PublicKey)>, DynError> {
        let mut users = HashMap::new();
        for hs_id in Homeserver::get_all_active_from_graph().await? {
            if self.hs_blacklist.is_blacklisted(&hs_id) {
                continue;
            }
            // A format-valid id need not be a curve point, and then no user's stream on it
            // can be read. That never changes, so its users get no task.
            let homeserver_id = match PubkyId::try_from(hs_id.as_str()) {
                Ok(homeserver_id) if homeserver_id.to_public_key().is_ok() => homeserver_id,
                _ => {
                    warn!(homeserver = %hs_id, "Homeserver id is not a valid public key, skipping its users");
                    continue;
                }
            };

            for user_id in user_hs_resolver::get_user_ids_by_homeserver(&hs_id).await? {
                let Ok(user_pk) = user_id.parse::<PublicKey>() else {
                    warn!(%user_id, "Invalid user public key, skipping");
                    continue;
                };
                let key = UserTaskKey {
                    user_id,
                    hs_id: hs_id.clone(),
                };
                users.insert(key, (homeserver_id.clone(), user_pk));
            }
        }
        Ok(users)
    }

    fn spawn(&self, key: &UserTaskKey, homeserver_id: PubkyId, user_pk: PublicKey) -> UserTask {
        let processor = Arc::new(UserEventProcessor::new(
            homeserver_id,
            user_pk,
            self.limit,
            self.event_handler.clone(),
            self.client.clone(),
            self.retry_scheduler.clone(),
            self.shutdown_rx.clone(),
        ));
        let read = move || {
            let processor = processor.clone();
            async move { processor.read().await }
        };
        let (stop_tx, stop_rx) = oneshot::channel();
        let handle = tokio::spawn(run_user_task(
            key.clone(),
            read,
            PollSchedule::new(self.timing),
            first_wait(self.timing.poll_interval),
            jittered,
            stop_rx,
            self.shutdown_rx.clone(),
        ));
        UserTask {
            stop_tx: Some(stop_tx),
            handle,
        }
    }

    /// The users whose tasks are running, the ones told to stop and not ended yet included.
    pub async fn running(&self) -> Vec<UserTaskKey> {
        let tasks = self.tasks.lock().await;
        tasks
            .iter()
            .filter(|(_, task)| !task.handle.is_finished())
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Tells every task to stop and waits for them to end, each after the read it is in.
    pub async fn shutdown(&self) {
        let mut tasks: Vec<UserTask> = self.tasks.lock().await.drain().map(|(_, t)| t).collect();
        // Every task is told before any is waited for, so their reads end side by side.
        for task in &mut tasks {
            task.stop_tx.take();
        }
        for task in tasks {
            if let Err(join_error) = task.handle.await {
                error!(error = ?join_error, "User task panicked");
            }
        }
    }
}

/// A user's first wait: somewhere within one poll interval, so the tasks started together,
/// as at startup, do not all read at once.
fn first_wait(poll_interval: Duration) -> Duration {
    poll_interval.mul_f64(rand::random::<f64>())
}

/// `wait`, made up to a tenth longer, so users read together drift apart.
fn jittered(wait: Duration) -> Duration {
    wait.saturating_add(wait.mul_f64(rand::random::<f64>() / 10.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::EventProcessorError;
    use crate::events::Event;
    use crate::homeserver::{HsError, HsStreamEvent};
    use nexus_common::db::PubkyClientResult;
    use nexus_common::models::user::{
        set_user_homeserver, PkdnsHomeserverResolver, PkdnsRecord, UserDetails,
    };
    use nexus_common::{StackConfig, StackManager};
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};
    use pubky::{Keypair, PubkyResource};

    /// A client every homeserver answers with nothing new.
    struct NothingNew;

    #[async_trait::async_trait]
    impl PkdnsHomeserverResolver for NothingNew {
        async fn resolve_record(&self, _user_pk: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
            Ok(PkdnsRecord::Missing)
        }
    }

    #[async_trait::async_trait]
    impl HomeserverClient for NothingNew {
        async fn user_events(
            &self,
            _hs: &PubkyId,
            _user: &PublicKey,
            _cursor: u64,
            _limit: u16,
        ) -> Result<Vec<HsStreamEvent>, HsError> {
            Ok(Vec::new())
        }

        async fn get_resource(
            &self,
            _hs: &PubkyId,
            _resource: &PubkyResource,
        ) -> Result<Vec<u8>, HsError> {
            unreachable!("no event is handled")
        }

        async fn get_blob(
            &self,
            _hs: Option<&PubkyId>,
            _resource: &PubkyResource,
        ) -> Result<Vec<u8>, HsError> {
            unreachable!("no event is handled")
        }
    }

    struct HandlesNothing;

    #[async_trait::async_trait]
    impl EventHandler for HandlesNothing {
        async fn handle(
            &self,
            _event: &Event,
            _homeserver_id: &PubkyId,
        ) -> Result<(), EventProcessorError> {
            unreachable!("no event is read")
        }
    }

    /// Reads the last data point of a u64 gauge, `None` when the instrument was not exported.
    fn gauge_value(metrics: &[ResourceMetrics], name: &str) -> Option<u64> {
        for resource_metrics in metrics {
            for scope_metrics in resource_metrics.scope_metrics() {
                for metric in scope_metrics.metrics().filter(|m| m.name() == name) {
                    let AggregatedMetrics::U64(MetricData::Gauge(gauge)) = metric.data() else {
                        continue;
                    };
                    return gauge.data_points().last().map(|point| point.value());
                }
            }
        }
        None
    }

    /// The gauge holds the tasks a sync left running. No task of a first sync can have ended
    /// by the time it returns, so the users other tests add to the shared graph do not make
    /// the two differ.
    #[tokio_shared_rt::test(shared)]
    async fn a_sync_records_the_tasks_it_left_running() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let homeserver_id = PubkyId::from(Keypair::random().public_key());
        Homeserver::new(homeserver_id.clone())
            .put_to_graph()
            .await?;
        let user_id = PubkyId::from(Keypair::random().public_key());
        UserDetails::from_pubky(user_id.clone())
            .put_to_graph()
            .await?;
        set_user_homeserver(&user_id, &homeserver_id).await?;
        // Tasks whose first read is, with near certainty, hours away
        let config = WatcherConfig {
            user_poll_interval_ms: 1_000 * 3_600 * 24 * 365,
            ..WatcherConfig::default()
        };
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut supervisor = UserTaskSupervisor::new(
            &config,
            Arc::new(NothingNew),
            Arc::new(HandlesNothing),
            Arc::new(RetryScheduler::from_config(&config)),
            shutdown_rx,
        );
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        supervisor.metrics = UserTaskMetrics::with_meter(provider.meter("test"));

        supervisor.sync().await?;
        let running = supervisor.running().await.len();
        provider.force_flush()?;
        let exported = exporter.get_finished_metrics()?;
        supervisor.shutdown().await;

        assert!(running >= 1, "the user of this test has a task");
        assert_eq!(
            gauge_value(&exported, "watcher.user_tasks.running"),
            Some(running as u64)
        );

        Ok(())
    }

    #[test]
    fn first_wait_is_within_one_poll_interval() {
        let poll_interval = Duration::from_secs(5);

        let waits: Vec<Duration> = (0..200).map(|_| first_wait(poll_interval)).collect();

        assert!(waits.iter().all(|wait| *wait < poll_interval), "{waits:?}");
        // Spread over the interval, not bunched at its start.
        assert!(waits.iter().any(|wait| *wait > poll_interval / 2));
    }

    #[test]
    fn jitter_only_lengthens_a_wait_and_by_at_most_a_tenth() {
        let wait = Duration::from_secs(100);

        let waits: Vec<Duration> = (0..200).map(|_| jittered(wait)).collect();

        assert!(
            waits
                .iter()
                .all(|w| *w >= wait && *w < Duration::from_secs(110)),
            "{waits:?}"
        );
        // Spread over the tenth, not all at the wait itself.
        assert!(waits.iter().any(|w| *w > Duration::from_secs(105)));
        assert_eq!(jittered(Duration::ZERO), Duration::ZERO);
        // A wait too long to lengthen stays as long as a wait can be.
        assert_eq!(jittered(Duration::MAX), Duration::MAX);
    }
}
