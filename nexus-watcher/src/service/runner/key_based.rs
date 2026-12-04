use super::{Cycle, HomeserverBackoff, UserNotFoundBackoff, UserResumePoints};
use crate::errors::EventProcessorError;
use crate::events::retry::RetryScheduler;
use crate::events::{Event, Handler};
use crate::service::indexer::{KeyBasedEventProcessor, NexusEventProcessor};
use crate::service::stats::{CycleReport, CycleStats, TurnStatus};
use crate::service::KEY_BASED_RUN_BUDGET;
use crate::METER_NAME;
use nexus_common::models::homeserver::{parse_hs_pubkey, Homeserver, HsBlacklist};
use nexus_common::types::DynError;
use nexus_common::WatcherConfig;
use opentelemetry::global;
use opentelemetry::metrics::{Gauge, Meter};
use pubky::PublicKey;
use pubky_social_specs::PubkyId;
use pubky_watcher::StreamReader;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::watch::Receiver;
use tracing::{debug, error, info, warn};

/// Metrics for the external-HS monitoring loop, recorded once per run in
/// [`KeyBasedEventProcessorRunner::after_cycle`].
///
/// Instruments come from the global meter, so they are no-ops until an
/// `SdkMeterProvider` is installed.
struct ExternalHsMetrics {
    /// Configured cap, see [WatcherConfig::monitored_homeservers_limit].
    monitored_limit: Gauge<u64>,
    /// External homeservers the last run selected for indexing.
    indexed: Gauge<u64>,
}

impl ExternalHsMetrics {
    /// Builds the instruments from the global meter.
    fn new() -> Self {
        Self::with_meter(global::meter(METER_NAME))
    }

    /// Builds the instruments from an explicit meter, for tests.
    fn with_meter(meter: Meter) -> Self {
        Self {
            monitored_limit: meter
                .u64_gauge("watcher.external_hs.monitored_limit")
                .with_description("Configured cap on the external homeservers monitored per run")
                .build(),
            indexed: meter
                .u64_gauge("watcher.external_hs.indexed")
                .with_description("External homeservers selected for indexing in the last run")
                .build(),
        }
    }

    /// Records one run: the cap in force and the homeservers it selected.
    fn record_run(&self, monitored_limit: usize, indexed: usize) {
        self.monitored_limit.record(monitored_limit as u64, &[]);
        self.indexed.record(indexed as u64, &[]);
    }
}

/// Exported on every external-HS run. A gauge keeps its last value while the
/// process is alive, so `watcher.external_hs.indexed` over
/// `watcher.external_hs.monitored_limit` is the saturation ratio: it reaches 1
/// when the eligible external homeservers fill the cap, which is when the limit
/// binds coverage. Exactly-filled and truncated both export 1.
static EXTERNAL_HS_METRICS: LazyLock<ExternalHsMetrics> = LazyLock::new(ExternalHsMetrics::new);

/// Runner for [KeyBasedEventProcessor]
pub struct KeyBasedEventProcessorRunner {
    /// See [WatcherConfig::key_based_events_limit]
    pub limit: u16,

    /// See [WatcherConfig::monitored_homeservers_limit]
    pub monitored_hs_limit: usize,

    pub event_handler: Arc<Handler>,
    /// Client the processors this runner builds read users' event streams through
    pub client: Arc<dyn StreamReader>,
    pub shutdown_rx: Receiver<bool>,

    /// Primary homeserver ID, excluded from the external targets list
    pub primary_homeserver: PubkyId,

    /// HS PKs that must never be indexed. Excluded from `homeservers` and re-checked
    /// by each [`KeyBasedEventProcessor`] this runner builds.
    pub hs_blacklist: HsBlacklist,

    /// Per-target exponential backoff state
    pub backoff: HomeserverBackoff,

    pub user_not_found_backoff: Arc<UserNotFoundBackoff>,

    pub user_resume_points: Arc<UserResumePoints>,

    /// How long each processor run may spend on its homeserver, see
    /// [`KeyBasedEventProcessor::budget`]
    pub budget: Duration,

    /// Scheduler shared with every processor this runner builds
    pub retry_scheduler: Arc<RetryScheduler>,
}

impl KeyBasedEventProcessorRunner {
    /// Creates a runner configured by `config`, sharing the given client, handler and scheduler
    pub fn new(
        config: &WatcherConfig,
        client: Arc<dyn StreamReader>,
        event_handler: Arc<Handler>,
        retry_scheduler: Arc<RetryScheduler>,
        shutdown_rx: Receiver<bool>,
    ) -> Self {
        Self {
            limit: config.key_based_events_limit,
            monitored_hs_limit: config.monitored_homeservers_limit,
            event_handler,
            client,
            shutdown_rx,
            primary_homeserver: PubkyId::from(config.homeserver.clone()),
            hs_blacklist: HsBlacklist::from_config(&config.stack),
            backoff: HomeserverBackoff::from_config(config),
            user_not_found_backoff: Arc::new(UserNotFoundBackoff::default()),
            user_resume_points: Arc::new(UserResumePoints::default()),
            budget: KEY_BASED_RUN_BUDGET,
            retry_scheduler,
        }
    }

    /// Returns the HS IDs relevant for this run, ordered by their priority.
    async fn hs_by_priority(&self) -> Result<Vec<String>, DynError> {
        let active_hs_ids = Homeserver::get_all_active_from_graph().await?;

        let result_hs_ids: Vec<String> = active_hs_ids
            .into_iter()
            // Exclude the primary HS, as it is processed separately
            .filter(|hs_id| hs_id != self.primary_homeserver.as_ref())
            // Exclude any blacklisted HS
            .filter(|hs_id| !self.hs_blacklist.is_blacklisted(hs_id))
            .collect();

        Ok(result_hs_ids)
    }
}

#[async_trait::async_trait]
impl Cycle<Event, EventProcessorError> for KeyBasedEventProcessorRunner {
    type Error = DynError;

    fn shutdown_rx(&self) -> Receiver<bool> {
        self.shutdown_rx.clone()
    }

    async fn build_run(&self, hs_pubkey: &PublicKey) -> Result<Arc<NexusEventProcessor>, DynError> {
        Ok(Arc::new(KeyBasedEventProcessor {
            hs_pubkey: hs_pubkey.clone(),
            hs_id: PubkyId::from(hs_pubkey.clone()),
            limit: self.limit,
            event_handler: self.event_handler.clone(),
            client: self.client.clone(),
            user_not_found_backoff: self.user_not_found_backoff.clone(),
            user_resume_points: self.user_resume_points.clone(),
            retry_scheduler: self.retry_scheduler.clone(),
            hs_blacklist: self.hs_blacklist.clone(),
            shutdown_rx: self.shutdown_rx.clone(),
            budget: self.budget,
        }))
    }

    /// The homeservers by priority, each parsed by [`parse_hs_pubkey`]. An id in the graph
    /// that is not the canonical text of a key is logged and gets no turn, so the primary and
    /// blacklist filters, which compare the graph text, can't be passed by another spelling.
    async fn homeservers(&self) -> Result<Vec<PublicKey>, DynError> {
        let hs_ids = self.hs_by_priority().await?;
        let mut hs_pubkeys = Vec::with_capacity(hs_ids.len());
        for hs_id in hs_ids {
            match parse_hs_pubkey(&hs_id) {
                Ok(hs_pubkey) => hs_pubkeys.push(hs_pubkey),
                Err(e) => error!(
                    homeserver = %hs_id,
                    error = %e,
                    "Homeserver id is no public key; skipping it"
                ),
            }
        }
        Ok(hs_pubkeys)
    }

    fn run_limit(&self) -> usize {
        self.monitored_hs_limit
    }

    async fn should_skip(&self, hs_pubkey: &PublicKey) -> bool {
        self.backoff.should_skip(&hs_pubkey.z32())
    }

    async fn record_turn(&self, hs_pubkey: &PublicKey, status: &TurnStatus) {
        record_run_status(&self.backoff, &hs_pubkey.z32(), status);
    }

    async fn after_cycle(&self, stats: CycleStats) -> CycleReport {
        for individual_run_stat in &stats.turns {
            let hs_id = PubkyId::from(individual_run_stat.hs_pubkey.clone());
            let duration = individual_run_stat.duration;
            let status = &individual_run_stat.status;
            debug!(homeserver = %hs_id, ?duration, ?status, "Event processor run completed");
        }

        let count_ok = stats.count_ok();
        let count_error = stats.count_error();
        let count_panic = stats.count_panic();
        let count_budget_spent = stats.count_budget_spent();
        let count_failed_to_build = stats.count_failed_to_build();
        let count_skipped = stats.count_skipped();

        // Recorded on every run, including an empty one, so the saturation ratio
        // always has a denominator in force.
        EXTERNAL_HS_METRICS.record_run(self.monitored_hs_limit, stats.turns.len() - count_skipped);

        let had_issues = count_error + count_panic + count_budget_spent + count_failed_to_build > 0;

        if had_issues {
            warn!(
                hs_ok = count_ok,
                hs_skipped = count_skipped,
                hs_failed_to_build = count_failed_to_build,
                hs_error = count_error,
                hs_panic = count_panic,
                hs_budget_spent = count_budget_spent,
                "Key-based indexing finished with issues"
            );
        } else if count_skipped > 0 {
            warn!(
                hs_ok = count_ok,
                hs_skipped = count_skipped,
                "Key-based indexing finished; some homeservers skipped (backoff)"
            );
        } else if count_ok == 0 {
            info!("Key-based indexing finished: no external homeservers");
        } else {
            info!(hs_ok = count_ok, "Key-based indexing finished");
        }

        CycleReport::new(stats)
    }
}

/// Records a run's status in the homeserver's backoff: only an `Ok` run resets it, and every
/// other status, a spent budget included, backs the homeserver off further.
fn record_run_status(backoff: &HomeserverBackoff, hs_id: &str, status: &TurnStatus) {
    if *status == TurnStatus::Ok {
        backoff.record_success(hs_id);
    } else {
        backoff.record_failure(hs_id);
    }
}

#[cfg(test)]
mod tests {
    use super::HomeserverBackoff;
    use super::{record_run_status, ExternalHsMetrics};
    use crate::service::stats::TurnStatus;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};

    /// Builds the metrics against an in-memory exporter.
    fn metered_metrics() -> (ExternalHsMetrics, SdkMeterProvider, InMemoryMetricExporter) {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let metrics = ExternalHsMetrics::with_meter(provider.meter("test"));
        (metrics, provider, exporter)
    }

    /// Reads the last data point of a u64 gauge, `None` when the instrument was
    /// not exported.
    fn gauge_value(metrics: &[ResourceMetrics], name: &str) -> Option<u64> {
        for resource_metrics in metrics {
            for scope_metrics in resource_metrics.scope_metrics() {
                for metric in scope_metrics.metrics().filter(|m| m.name() == name) {
                    let AggregatedMetrics::U64(MetricData::Gauge(gauge)) = metric.data() else {
                        continue;
                    };
                    let mut value = None;
                    for data_point in gauge.data_points() {
                        value = Some(data_point.value());
                    }
                    return value;
                }
            }
        }
        None
    }

    #[test]
    fn records_the_limit_and_the_selected_homeservers() {
        let (metrics, provider, exporter) = metered_metrics();

        metrics.record_run(50, 47);
        provider.force_flush().unwrap();
        let exported = exporter.get_finished_metrics().unwrap();

        assert_eq!(
            gauge_value(&exported, "watcher.external_hs.monitored_limit"),
            Some(50),
            "the configured cap must be exported, it is the ratio's denominator"
        );
        assert_eq!(
            gauge_value(&exported, "watcher.external_hs.indexed"),
            Some(47),
            "the homeservers the run selected must be exported"
        );
    }

    /// An `Ok` run ends a homeserver's backoff, so it is polled again at once.
    #[test]
    fn ok_run_resets_the_backoff() {
        let backoff = HomeserverBackoff::new(60, 3600);
        record_run_status(&backoff, "hs1", &TurnStatus::Error);

        record_run_status(&backoff, "hs1", &TurnStatus::Ok);

        assert_eq!(backoff.next_backoff_secs_for("hs1"), None);
        assert!(!backoff.should_skip("hs1"));
    }

    /// A homeserver should not need more than one budget, so each spent budget backs it off
    /// further, as a failure does.
    #[test]
    fn spent_budgets_in_a_row_double_the_backoff() {
        let backoff = HomeserverBackoff::new(60, 3600);

        for _ in 0..2 {
            record_run_status(&backoff, "hs1", &TurnStatus::BudgetSpent);
        }

        assert_eq!(backoff.next_backoff_secs_for("hs1"), Some(240));
    }
}
