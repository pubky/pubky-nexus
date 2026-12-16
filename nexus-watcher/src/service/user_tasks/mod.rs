//! One task per user: each user Nexus reads is read by their own task, whatever the other
//! users and their homeservers do.

mod schedule;
mod task;

pub use schedule::{PollSchedule, PollTiming};

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use nexus_common::db::{fetch_all_rows_from_graph, fetch_key_from_graph, queries};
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
    /// Users who carry trust and whom [`WatcherConfig::max_user_tasks`] leaves without a
    /// task. Anything above 0 means trusted users are not read.
    trusted_without_task: Gauge<u64>,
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
            trusted_without_task: meter
                .u64_gauge("watcher.user_tasks.trusted_without_task")
                .with_description(
                    "Trusted users max_user_tasks left without a task at the last sync",
                )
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

/// A user to read, with the keys their task asks the homeserver with.
struct UserToRead {
    key: UserTaskKey,
    homeserver_id: PubkyId,
    user_pk: PublicKey,
}

impl UserToRead {
    /// `None`, with a warning, when the user's id is not a public key: they cannot be asked
    /// for, and that never changes.
    fn new(user_id: String, homeserver_id: &PubkyId) -> Option<Self> {
        let Ok(user_pk) = user_id.parse::<PublicKey>() else {
            warn!(%user_id, "Invalid user public key, skipping");
            return None;
        };
        Some(Self {
            key: UserTaskKey {
                user_id,
                hs_id: homeserver_id.to_string(),
            },
            homeserver_id: homeserver_id.clone(),
            user_pk,
        })
    }
}

/// The homeserver's id as a key to ask it with. `None`, with a warning, when it is not one:
/// a format-valid id need not be a curve point, and then no user's stream on it can be read.
/// That never changes, so its users get no task.
fn homeserver_key(hs_id: &str) -> Option<PubkyId> {
    match PubkyId::try_from(hs_id) {
        Ok(homeserver_id) if homeserver_id.to_public_key().is_ok() => Some(homeserver_id),
        _ => {
            warn!(homeserver = %hs_id, "Homeserver id is not a valid public key, skipping its users");
            None
        }
    }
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
///
/// With [`WatcherConfig::max_user_tasks`] set, no more tasks than that exist at any time,
/// and the users beyond it are not read.
pub struct UserTaskSupervisor {
    /// See [WatcherConfig::key_based_events_limit]
    limit: u16,
    timing: PollTiming,
    /// See [WatcherConfig::max_user_tasks]
    max_tasks: Option<usize>,
    /// Whether the last sync found more users to read than [`Self::max_tasks`].
    users_left_out: AtomicBool,
    /// See [WatcherConfig::moderation_id]. Under a limit it is the first user read.
    moderator: PubkyId,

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
            max_tasks: config.max_user_tasks,
            users_left_out: AtomicBool::new(false),
            moderator: config.moderation_id.clone(),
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
    ///
    /// With [`WatcherConfig::max_user_tasks`] set, only the first users up to it are read,
    /// see [`Self::first_users_to_read`].
    pub async fn sync(&self) -> Result<(), DynError> {
        // Tasks end by themselves at shutdown, and must not be started again.
        if *self.shutdown_rx.borrow() {
            return Ok(());
        }
        let (users, trusted_without_task) = match self.max_tasks {
            None => (self.users_to_read().await?, 0),
            Some(max_tasks) => (
                self.first_users_to_read(max_tasks).await?,
                self.trusted_users_left_out(max_tasks).await?,
            ),
        };
        self.reconcile(users).await;
        self.metrics
            .trusted_without_task
            .record(trusted_without_task, &[]);
        Ok(())
    }

    /// Stops the tasks of the users not in `users` and starts one for each user in it that
    /// has none, in the order given, for as long as [`Self::max_tasks`] allows another.
    async fn reconcile(&self, users: Vec<UserToRead>) {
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
        {
            let to_read: HashSet<&UserTaskKey> = users.iter().map(|user| &user.key).collect();
            for (key, task) in tasks.iter_mut() {
                if to_read.contains(key) {
                    continue;
                }
                if let Some(stop_tx) = task.stop_tx.take() {
                    // The task may have ended since it was checked above; then no one is
                    // listening.
                    let _ = stop_tx.send(());
                    stopped += 1;
                }
            }
        }

        let mut started = 0;
        for user in users {
            // A task told to stop counts until it has ended, so the tasks never outnumber
            // the limit. The users it keeps waiting get their task at a later sync.
            if self.max_tasks.is_some_and(|max| tasks.len() >= max) {
                break;
            }
            if tasks.contains_key(&user.key) {
                continue;
            }
            let task = self.spawn(&user);
            tasks.insert(user.key, task);
            started += 1;
        }

        self.metrics.running.record(tasks.len() as u64, &[]);
        if started + stopped > 0 {
            info!(started, stopped, running = tasks.len(), "User tasks synced");
        }
    }

    /// The users to read, each with the homeserver they are read from: the users with a
    /// mapping that is not stale to a homeserver that is not blacklisted.
    async fn users_to_read(&self) -> Result<Vec<UserToRead>, DynError> {
        let mut users = Vec::new();
        for hs_id in Homeserver::get_all_active_from_graph().await? {
            if self.hs_blacklist.is_blacklisted(&hs_id) {
                continue;
            }
            let Some(homeserver_id) = homeserver_key(&hs_id) else {
                continue;
            };
            for user_id in user_hs_resolver::get_user_ids_by_homeserver(&hs_id).await? {
                users.extend(UserToRead::new(user_id, &homeserver_id));
            }
        }
        Ok(users)
    }

    /// The users to read when at most `max_tasks` may be: of the users [`Self::users_to_read`]
    /// lists, the moderator first, then the most trusted, then by their id. An account costs
    /// nothing to make, so the tasks go first to the users whom trusted users vouch for. The
    /// moderator's takedowns are events of a user like any other, read by a task of theirs.
    ///
    /// Logs once, when there start to be more users than tasks for them.
    async fn first_users_to_read(&self, max_tasks: usize) -> Result<Vec<UserToRead>, DynError> {
        // One user more than may be read tells whether any is left out.
        let query = queries::get::get_first_active_users_with_homeserver(
            max_tasks.saturating_add(1),
            &self.moderator,
            &self.hs_blacklist.ids(),
        );
        let mut rows = fetch_all_rows_from_graph(query).await?;
        let left_out = rows.len() > max_tasks;
        rows.truncate(max_tasks);
        let was_left_out = self.users_left_out.swap(left_out, Ordering::Relaxed);
        if left_out && !was_left_out {
            warn!(
                max_user_tasks = max_tasks,
                "More users to read than max_user_tasks: the users beyond it are not read"
            );
        }

        let mut users = Vec::with_capacity(rows.len());
        for row in rows {
            let hs_id: String = row.get("hs_id")?;
            let Some(homeserver_id) = homeserver_key(&hs_id) else {
                continue;
            };
            users.extend(UserToRead::new(row.get("user_id")?, &homeserver_id));
        }
        Ok(users)
    }

    /// How many users who carry trust the limit leaves without a task. They come first, so
    /// it is the number of them past `max_tasks`. The moderator counts as one of them: it
    /// takes the first place, and is left without a task only by a limit of 0. Only asked
    /// of the graph when the last [`Self::first_users_to_read`] left any user out.
    async fn trusted_users_left_out(&self, max_tasks: usize) -> Result<u64, DynError> {
        if !self.users_left_out.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let query =
            queries::get::count_trusted_active_users(&self.moderator, &self.hs_blacklist.ids());
        let trusted: u64 = fetch_key_from_graph(query, "trusted_users")
            .await?
            .unwrap_or_default();
        Ok(trusted.saturating_sub(max_tasks as u64))
    }

    fn spawn(&self, user: &UserToRead) -> UserTask {
        let processor = Arc::new(UserEventProcessor::new(
            user.homeserver_id.clone(),
            user.user_pk.clone(),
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
            user.key.clone(),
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
    use nexus_common::db::graph::exec::exec_single_row;
    use nexus_common::db::graph::Query;
    use nexus_common::db::PubkyClientResult;
    use nexus_common::models::user::{
        set_user_homeserver, set_user_homeserver_stale, PkdnsHomeserverResolver, PkdnsRecord,
        UserDetails,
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
        // No limit, so no user is left without a task, trusted or not.
        assert_eq!(
            gauge_value(&exported, "watcher.user_tasks.trusted_without_task"),
            Some(0)
        );

        Ok(())
    }

    /// A supervisor of tasks whose first read is, with near certainty, hours away, and the
    /// shutdown sender its tasks end without.
    fn supervisor(
        max_user_tasks: Option<usize>,
        hs_blacklist: Vec<PubkyId>,
    ) -> (UserTaskSupervisor, tokio::sync::watch::Sender<bool>) {
        let mut config = WatcherConfig {
            user_poll_interval_ms: 1_000 * 3_600 * 24 * 365,
            max_user_tasks,
            ..WatcherConfig::default()
        };
        config.stack.net.external_hs_pk_blacklist = hs_blacklist;
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let supervisor = UserTaskSupervisor::new(
            &config,
            Arc::new(NothingNew),
            Arc::new(HandlesNothing),
            Arc::new(RetryScheduler::from_config(&config)),
            shutdown_rx,
        );
        (supervisor, shutdown_tx)
    }

    fn random_id() -> PubkyId {
        PubkyId::from(Keypair::random().public_key())
    }

    /// A user to read who is in no graph.
    fn user_to_read() -> UserToRead {
        UserToRead::new(random_id().to_string(), &random_id()).expect("a valid key")
    }

    fn copy_of(user: &UserToRead) -> UserToRead {
        UserToRead {
            key: user.key.clone(),
            homeserver_id: user.homeserver_id.clone(),
            user_pk: user.user_pk.clone(),
        }
    }

    /// The users with a task, running or ended, sorted.
    async fn users_with_a_task(supervisor: &UserTaskSupervisor) -> Vec<String> {
        let tasks = supervisor.tasks.lock().await;
        let mut users: Vec<String> = tasks.keys().map(|key| key.user_id.clone()).collect();
        users.sort();
        users
    }

    fn sorted(users: &[&UserToRead]) -> Vec<String> {
        let mut users: Vec<String> = users.iter().map(|u| u.key.user_id.clone()).collect();
        users.sort();
        users
    }

    #[tokio::test]
    async fn without_a_limit_every_user_gets_a_task() {
        let (supervisor, _shutdown_tx) = supervisor(None, Vec::new());
        let (a, b, c) = (user_to_read(), user_to_read(), user_to_read());

        supervisor
            .reconcile(vec![copy_of(&a), copy_of(&b), copy_of(&c)])
            .await;

        assert_eq!(users_with_a_task(&supervisor).await, sorted(&[&a, &b, &c]));
        supervisor.shutdown().await;
    }

    /// The users are given most deserving first, so the ones past the limit go without.
    #[tokio::test]
    async fn a_limit_gives_tasks_to_the_first_users_only() {
        let (supervisor, _shutdown_tx) = supervisor(Some(2), Vec::new());
        let (a, b, c) = (user_to_read(), user_to_read(), user_to_read());

        supervisor
            .reconcile(vec![copy_of(&a), copy_of(&b), copy_of(&c)])
            .await;

        assert_eq!(users_with_a_task(&supervisor).await, sorted(&[&a, &b]));
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn a_limit_of_zero_gives_no_user_a_task() {
        let (supervisor, _shutdown_tx) = supervisor(Some(0), Vec::new());

        supervisor.reconcile(vec![user_to_read()]).await;

        assert!(users_with_a_task(&supervisor).await.is_empty());
    }

    /// A user who takes the place of another gets their task once the other's has ended, so
    /// the tasks never outnumber the limit. Each sync that changed the tasks logs what it
    /// did, which is how an operator sees a limit take effect.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_task_told_to_stop_holds_its_place_until_it_has_ended() {
        let (supervisor, _shutdown_tx) = supervisor(Some(2), Vec::new());
        let (a, b, c) = (user_to_read(), user_to_read(), user_to_read());
        supervisor.reconcile(vec![copy_of(&a), copy_of(&b)]).await;
        assert!(logs_contain("started=2 stopped=0 running=2"));

        supervisor.reconcile(vec![copy_of(&c), copy_of(&a)]).await;

        assert_eq!(users_with_a_task(&supervisor).await, sorted(&[&a, &b]));
        assert!(logs_contain("started=0 stopped=1 running=2"));

        while supervisor.running().await.contains(&b.key) {
            tokio::task::yield_now().await;
        }
        supervisor.reconcile(vec![copy_of(&c), copy_of(&a)]).await;

        assert_eq!(users_with_a_task(&supervisor).await, sorted(&[&a, &c]));
        assert!(logs_contain("started=1 stopped=0 running=2"));
        supervisor.shutdown().await;
    }

    /// Puts a user in the graph, bound to `homeserver`.
    async fn create_user_on(
        homeserver: &PubkyId,
        indexed_at: i64,
        trust: Option<f64>,
    ) -> Result<PubkyId, DynError> {
        let user_id = random_id();
        let mut user = UserDetails::from_pubky(user_id.clone());
        user.indexed_at = indexed_at;
        user.put_to_graph().await?;
        set_user_homeserver(&user_id, homeserver).await?;
        if let Some(trust) = trust {
            let query = Query::new(
                "user_task_limit_test_set_trust",
                "MATCH (u:User {id: $id}) SET u.trust = $trust",
            )
            .param("id", user_id.to_string())
            .param("trust", trust);
            exec_single_row(query).await?;
        }
        Ok(user_id)
    }

    /// Removes the users a test created. One that carries trust would otherwise stay in the
    /// trust ranking every other test shares.
    async fn delete_users(users: &[&PubkyId]) -> Result<(), DynError> {
        let ids: Vec<String> = users.iter().map(|id| id.to_string()).collect();
        let query = Query::new(
            "user_task_limit_test_delete_users",
            "MATCH (u:User) WHERE u.id IN $ids DETACH DELETE u",
        )
        .param("ids", ids);
        exec_single_row(query).await?;
        Ok(())
    }

    /// More users than the whole shared graph holds, so the limit cuts none of them off.
    const NO_USER_LEFT_OUT: usize = 10_000_000;

    /// Users come in the order of their trust, then of their id. Neither the trust their
    /// homeserver hosts nor their `indexed_at` gives them a place.
    ///
    /// The graph is shared with every other test, so only the order of this test's users
    /// among themselves is looked at. The trust is below any the fixtures carry.
    #[tokio_shared_rt::test(shared)]
    async fn under_a_limit_users_come_by_trust_then_id() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let homeserver = random_id();
        Homeserver::new(homeserver.clone()).put_to_graph().await?;
        let blacklisted_homeserver = random_id();
        Homeserver::new(blacklisted_homeserver.clone())
            .put_to_graph()
            .await?;
        // Hosts more trust than `homeserver` does, with the most trusted user of the two: a
        // homeserver's trust gives its users without trust no place.
        let other_homeserver = random_id();
        Homeserver::new(other_homeserver.clone())
            .put_to_graph()
            .await?;
        let now = chrono::Utc::now().timestamp_millis();
        // Indexed at times that go against the order of their ids, whatever the ids are.
        let mut untrusted = vec![
            create_user_on(&homeserver, now, None).await?,
            create_user_on(&homeserver, now, None).await?,
            create_user_on(&other_homeserver, now, None).await?,
            create_user_on(&homeserver, now, None).await?,
        ];
        untrusted.sort_by_key(|id| id.to_string());
        for (place, user) in untrusted.iter().enumerate() {
            let query = Query::new(
                "user_task_limit_test_set_indexed_at",
                "MATCH (u:User {id: $id}) SET u.indexed_at = $indexed_at",
            )
            .param("id", user.to_string())
            .param("indexed_at", now - place as i64 * 1_000);
            exec_single_row(query).await?;
        }
        let trusted = create_user_on(&homeserver, now, Some(0.02)).await?;
        let more_trusted = create_user_on(&other_homeserver, now, Some(0.03)).await?;
        let on_blacklisted = create_user_on(&blacklisted_homeserver, 0, Some(0.04)).await?;
        // The most trusted of all, and not read: their mapping is stale.
        let with_a_stale_mapping = create_user_on(&homeserver, 0, Some(0.05)).await?;
        set_user_homeserver_stale(&with_a_stale_mapping, true, None).await?;
        let (supervisor, _shutdown_tx) =
            supervisor(Some(NO_USER_LEFT_OUT), vec![blacklisted_homeserver.clone()]);

        // Cleaned up before the `?` and the asserts, so a failure leaves no trusted user.
        let users = supervisor.first_users_to_read(NO_USER_LEFT_OUT).await;
        let mut created: Vec<&PubkyId> = untrusted.iter().collect();
        created.extend([
            &trusted,
            &more_trusted,
            &on_blacklisted,
            &with_a_stale_mapping,
        ]);
        delete_users(&created).await?;
        let users = users?;

        let place = |user: &PubkyId| {
            users
                .iter()
                .position(|listed| listed.key.user_id == user.to_string())
        };
        let expected: Vec<&PubkyId> = [&more_trusted, &trusted]
            .into_iter()
            .chain(&untrusted)
            .collect();
        let places: Vec<usize> = expected
            .iter()
            .map(|user| place(user).expect("a user of this test is listed"))
            .collect();
        assert!(places.is_sorted(), "{places:?}");
        assert_eq!(
            users[places[0]].key.hs_id,
            other_homeserver.to_string(),
            "a user is listed with their homeserver"
        );
        assert_eq!(place(&on_blacklisted), None);
        assert_eq!(place(&with_a_stale_mapping), None);

        Ok(())
    }

    /// The moderator gets the first task, whatever trust the other users carry and their
    /// own lack of it: a limit of 1 reads the moderator alone, and only 0 reads nobody.
    #[tokio_shared_rt::test(shared)]
    async fn under_a_limit_the_moderator_is_read_first() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let homeserver = random_id();
        Homeserver::new(homeserver.clone()).put_to_graph().await?;
        // More trust than the trust rank gives any user.
        let trusted = create_user_on(&homeserver, 0, Some(2.0)).await?;
        let moderator = create_user_on(&homeserver, 0, None).await?;
        let (mut one, _one_shutdown_tx) = supervisor(Some(1), Vec::new());
        one.moderator = moderator.clone();
        let (mut off, _off_shutdown_tx) = supervisor(Some(0), Vec::new());
        off.moderator = moderator.clone();
        // With a moderator that is not in the graph, the order is the one of the trust.
        let (mut not_the_moderator, _shutdown_tx) = supervisor(Some(1), Vec::new());
        not_the_moderator.moderator = random_id();

        // Cleaned up before the `?` and the asserts, so a failure leaves no trusted user.
        let read = async {
            Ok::<_, DynError>((
                one.first_users_to_read(1).await?,
                off.first_users_to_read(0).await?,
                not_the_moderator.first_users_to_read(1).await?,
            ))
        }
        .await;
        delete_users(&[&trusted, &moderator]).await?;
        let (with_one_task, with_no_task, with_another_moderator) = read?;

        let ids = |users: &[UserToRead]| -> Vec<String> {
            users.iter().map(|user| user.key.user_id.clone()).collect()
        };
        assert_eq!(ids(&with_one_task), [moderator.to_string()]);
        assert!(with_no_task.is_empty());
        assert_eq!(ids(&with_another_moderator), [trusted.to_string()]);

        Ok(())
    }

    /// The warning is for the change: a limit that keeps leaving users out says so once.
    #[tokio_shared_rt::test(shared)]
    #[tracing_test::traced_test]
    async fn a_limit_that_leaves_users_out_is_logged_once() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let homeserver = random_id();
        Homeserver::new(homeserver.clone()).put_to_graph().await?;
        create_user_on(&homeserver, 0, None).await?;
        create_user_on(&homeserver, 0, None).await?;
        let warnings = |expected: usize| {
            logs_assert(move |lines: &[&str]| {
                let warnings = lines
                    .iter()
                    .filter(|line| line.contains("More users to read than max_user_tasks"))
                    .count();
                (warnings == expected)
                    .then_some(())
                    .ok_or(format!("{warnings} warnings, expected {expected}"))
            })
        };

        let (roomy, _shutdown_tx) = supervisor(Some(NO_USER_LEFT_OUT), Vec::new());
        roomy.first_users_to_read(NO_USER_LEFT_OUT).await?;
        warnings(0);

        let (tight, _tight_shutdown_tx) = supervisor(Some(1), Vec::new());
        assert_eq!(tight.first_users_to_read(1).await?.len(), 1);
        warnings(1);
        assert_eq!(tight.first_users_to_read(1).await?.len(), 1);
        assert_eq!(tight.first_users_to_read(1).await?.len(), 1);
        warnings(1);

        Ok(())
    }

    /// The graph holds this test's two users at least, and one task is all a sync starts.
    #[tokio_shared_rt::test(shared)]
    async fn a_sync_starts_no_more_tasks_than_the_limit() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let homeserver = random_id();
        Homeserver::new(homeserver.clone()).put_to_graph().await?;
        create_user_on(&homeserver, 0, None).await?;
        create_user_on(&homeserver, 0, None).await?;
        let (limited, _shutdown_tx) = supervisor(Some(1), Vec::new());
        let (off, _off_shutdown_tx) = supervisor(Some(0), Vec::new());

        limited.sync().await?;
        off.sync().await?;

        assert_eq!(limited.running().await.len(), 1);
        assert!(off.running().await.is_empty());
        limited.shutdown().await;

        Ok(())
    }

    /// The users counted are the ones who carry trust, and the moderator, among the users
    /// read: not the ones of a blacklisted homeserver, nor the ones whose mapping is stale.
    /// This test's three users without trust are listed and not counted.
    ///
    /// The count is of the whole graph, and compared between reads, so this test runs alone
    /// (`.config/nextest.toml`).
    #[tokio_shared_rt::test(shared)]
    async fn the_trusted_users_a_limit_leaves_without_a_task_are_counted() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await?;
        let homeserver = random_id();
        Homeserver::new(homeserver.clone()).put_to_graph().await?;
        let trusted = [
            create_user_on(&homeserver, 0, Some(0.02)).await?,
            create_user_on(&homeserver, 0, Some(0.03)).await?,
        ];
        let untrusted = [
            create_user_on(&homeserver, 0, None).await?,
            create_user_on(&homeserver, 0, None).await?,
            create_user_on(&homeserver, 0, None).await?,
        ];
        let no_moderator = random_id();
        let (mut roomy, _roomy_shutdown_tx) = supervisor(Some(NO_USER_LEFT_OUT), Vec::new());
        let (mut off, _off_shutdown_tx) = supervisor(Some(0), Vec::new());
        let (mut moderated, _moderated_shutdown_tx) = supervisor(Some(0), Vec::new());
        let (mut blacklisting, _blacklisting_shutdown_tx) =
            supervisor(Some(0), vec![homeserver.clone()]);
        let (mut one, _one_shutdown_tx) = supervisor(Some(1), Vec::new());
        let (mut trusted_moderator, _trusted_moderator_shutdown_tx) =
            supervisor(Some(0), Vec::new());
        for supervisor in [&mut roomy, &mut off, &mut one] {
            supervisor.moderator = no_moderator.clone();
        }
        // A moderator without trust is counted with the trusted, if it is read. One that
        // carries trust is counted once.
        moderated.moderator = untrusted[0].clone();
        blacklisting.moderator = untrusted[0].clone();
        trusted_moderator.moderator = trusted[1].clone();
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        one.metrics = UserTaskMetrics::with_meter(provider.meter("test"));

        // Cleaned up before the `?` and the asserts, so a failure leaves no trusted user.
        let counted = async {
            // No listing has left a user out yet: the graph is not asked.
            let before_a_listing = off.trusted_users_left_out(0).await?;
            let listed = roomy.first_users_to_read(NO_USER_LEFT_OUT).await?.len();
            // As after a sync that left users out: the trusted are counted, and all of them
            // are within the limit.
            roomy.users_left_out.store(true, Ordering::Relaxed);
            let with_room_for_all = roomy.trusted_users_left_out(NO_USER_LEFT_OUT).await?;
            off.first_users_to_read(0).await?;
            let with_room_for_none = off.trusted_users_left_out(0).await?;
            moderated.users_left_out.store(true, Ordering::Relaxed);
            let with_a_moderator = moderated.trusted_users_left_out(0).await?;
            trusted_moderator
                .users_left_out
                .store(true, Ordering::Relaxed);
            let with_a_trusted_moderator = trusted_moderator.trusted_users_left_out(0).await?;
            blacklisting.users_left_out.store(true, Ordering::Relaxed);
            let without_their_homeserver = blacklisting.trusted_users_left_out(0).await?;
            one.sync().await?;
            set_user_homeserver_stale(&trusted[0], true, None).await?;
            let with_one_stale = off.trusted_users_left_out(0).await?;
            set_user_homeserver_stale(&untrusted[0], true, None).await?;
            let with_a_stale_moderator = moderated.trusted_users_left_out(0).await?;
            Ok::<_, DynError>((
                before_a_listing,
                listed as u64,
                with_room_for_all,
                with_room_for_none,
                with_a_moderator,
                with_a_trusted_moderator,
                without_their_homeserver,
                with_one_stale,
                with_a_stale_moderator,
            ))
        }
        .await;
        delete_users(&[&trusted[0], &trusted[1]]).await?;
        one.shutdown().await;
        provider.force_flush()?;
        let exported = exporter.get_finished_metrics()?;
        let (
            before_a_listing,
            listed,
            with_room_for_all,
            with_room_for_none,
            with_a_moderator,
            with_a_trusted_moderator,
            without_their_homeserver,
            with_one_stale,
            with_a_stale_moderator,
        ) = counted?;

        assert_eq!(before_a_listing, 0);
        assert_eq!(with_room_for_all, 0);
        assert!(with_room_for_none >= 2, "{with_room_for_none}");
        assert!(
            with_room_for_none < listed,
            "{with_room_for_none} trusted of {listed} users"
        );
        assert_eq!(with_a_moderator, with_room_for_none + 1);
        assert_eq!(with_a_trusted_moderator, with_room_for_none);
        assert_eq!(without_their_homeserver, with_room_for_none - 2);
        assert_eq!(with_one_stale, with_room_for_none - 1);
        assert_eq!(with_a_stale_moderator, with_one_stale);
        let recorded = gauge_value(&exported, "watcher.user_tasks.trusted_without_task");
        assert!(recorded >= Some(1), "{recorded:?}");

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
