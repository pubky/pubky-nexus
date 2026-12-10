//! # User Homeserver Resolver
//!
//! Periodic task that resolves each user's homeserver and persists
//! the `(:User)-[:HOSTED_BY]->(:Homeserver)` relationship in Neo4j.
//!
//! The PKDNS record a mapping was last applied from is kept on the edge: the
//! signed packet itself, hex-encoded, and its timestamp. Anyone can check the
//! key holder's signature over it, so the graph carries proof of what the user
//! published, not only what nexus concluded from it. A missing record cannot
//! be kept and leaves the stored one.

use nexus_common::db::{fetch_key_from_graph, fetch_row_from_graph, queries, GraphResult};
use nexus_common::models::user::{
    set_user_homeserver_from_record, set_user_homeserver_stale, PkdnsHomeserverResolver,
    PkdnsRecord, UserIngestor,
};
use nexus_common::types::DynError;
use nexus_common::WatcherConfig;
use opentelemetry::metrics::{Counter, Gauge, Histogram};
use opentelemetry::{global, KeyValue};
use pubky::PublicKey;
use pubky_social_specs::PubkyId;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch::Receiver;
use tracing::{debug, error, info, warn};

static HS_RESOLVER_METRICS: LazyLock<HsResolverMetrics> = LazyLock::new(HsResolverMetrics::new);

/// First wait before an unbound user is looked up again. Doubles per
/// consecutive empty lookup, capped at the resolution TTL.
const UNBOUND_RETRY_INITIAL: Duration = Duration::from_secs(60);

/// In-memory backoff for users with no `HOSTED_BY` edge whose lookup returned
/// nothing published.
///
/// The graph TTL (`HOSTED_BY.resolved_at`) only gates bound users, so without
/// this an unbound user is looked up on every tick. An empty answer can also be
/// a transient DHT or relay miss, so the wait starts short and doubles per
/// consecutive empty lookup up to the TTL: a miss costs a minute, a key that
/// publishes nothing settles at one lookup per TTL. Kept in memory so the
/// resolver writes nothing for users it could not resolve; a restart only costs
/// one extra round of lookups.
#[derive(Default)]
pub struct UnboundBackoff {
    entries: Mutex<HashMap<String, UnboundEntry>>,
}

struct UnboundEntry {
    next_attempt: Instant,
    wait: Duration,
}

impl UnboundBackoff {
    /// Keeps the users whose next lookup is due, and forgets entries for users
    /// no longer in `user_ids` (bound or deleted since), so the map never
    /// outgrows the unbound population.
    fn retain_due(&self, user_ids: Vec<String>, now: Instant) -> Vec<String> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let present: HashSet<&str> = user_ids.iter().map(String::as_str).collect();
        entries.retain(|user_id, _| present.contains(user_id.as_str()));
        user_ids
            .into_iter()
            .filter(|user_id| {
                entries
                    .get(user_id)
                    .is_none_or(|entry| entry.next_attempt <= now)
            })
            .collect()
    }

    /// Records an empty lookup: the user waits twice as long as last time,
    /// starting at [`UNBOUND_RETRY_INITIAL`] and capped at `ttl`.
    fn record_unbound(&self, user_id: &str, now: Instant, ttl: Duration) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let wait = match entries.get(user_id) {
            Some(entry) => entry.wait.saturating_mul(2),
            None => UNBOUND_RETRY_INITIAL,
        }
        .min(ttl);
        entries.insert(
            user_id.to_string(),
            UnboundEntry {
                next_attempt: now + wait,
                wait,
            },
        );
    }

    /// Clears the user's backoff after a lookup that returned a homeserver.
    fn clear(&self, user_id: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(user_id);
    }
}

pub struct UserHsResolverRunner {
    resolver: Arc<dyn PkdnsHomeserverResolver>,
    ingestor: UserIngestor,
    moderator: PubkyId,
    ttl_ms: u64,
    unbound_backoff: UnboundBackoff,
    shutdown_rx: Receiver<bool>,
}

impl UserHsResolverRunner {
    pub fn from_config(
        config: &WatcherConfig,
        resolver: Arc<dyn PkdnsHomeserverResolver>,
        shutdown_rx: Receiver<bool>,
    ) -> Self {
        Self {
            ingestor: UserIngestor::from_config(&config.stack, resolver.clone()),
            moderator: config.moderation_id.clone(),
            resolver,
            ttl_ms: config.hs_resolver_ttl,
            unbound_backoff: UnboundBackoff::default(),
            shutdown_rx,
        }
    }

    pub async fn run(&self) -> Result<(), DynError> {
        let mut shutdown_rx = self.shutdown_rx.clone();
        let result = run(
            self.resolver.as_ref(),
            self.ttl_ms,
            &self.unbound_backoff,
            &mut shutdown_rx,
        )
        .await;
        if !*shutdown_rx.borrow() {
            ingest_moderator(&self.ingestor, &self.moderator).await;
        }
        result
    }
}

/// Ingests the moderator when it has no homeserver binding, and warns while it stays
/// unbound: the key-based runner reads only bound users, so until then no takedown is
/// applied. Runs every tick, so a lookup that fails at start-up is tried again on the
/// next one; a bound moderator costs one graph query.
async fn ingest_moderator(ingestor: &UserIngestor, moderator: &PubkyId) {
    let id = moderator.as_ref();
    let reason = match get_user_homeserver(id).await {
        Ok(Some(_)) => return,
        Err(e) => e.to_string(),
        // Writes nothing when the key publishes no homeserver, or when the user row exists.
        Ok(None) => match ingestor.maybe_ingest_user(moderator).await {
            Err(e) => e.to_string(),
            Ok(()) => match get_user_homeserver(id).await {
                Ok(Some(_)) => return,
                Ok(None) => "no homeserver binding".to_string(),
                Err(e) => e.to_string(),
            },
        },
    };
    warn!(
        moderator = id,
        reason, "Moderator not bound to a homeserver: takedowns are not applied"
    );
}

/// Main entry point for one cycle of the periodic task.
///
/// `ttl_ms` controls the minimum time before a user's mapping is re-resolved.
/// Users whose `HOSTED_BY.resolved_at` is newer than `ttl_ms` are skipped, and
/// so are unbound users still waiting out their `unbound_backoff`.
///
/// `shutdown_rx` cancels the in-flight resolution on shutdown; cancelled users
/// get re-picked-up on the next run via TTL.
pub async fn run(
    resolver: &dyn PkdnsHomeserverResolver,
    ttl_ms: u64,
    unbound_backoff: &UnboundBackoff,
    shutdown_rx: &mut Receiver<bool>,
) -> Result<(), DynError> {
    let user_ids = get_users_needing_resolution(ttl_ms).await?;
    let user_ids = unbound_backoff.retain_due(user_ids, Instant::now());
    let user_pks: Vec<PublicKey> = user_ids
        .iter()
        .filter_map(|user_id| {
            // For the user_ids that fail to convert, we log an error message and skip them
            user_id
                .parse::<PublicKey>()
                .map_err(|e| error!(%user_id, error = %e, "Failed to parse user_id"))
                .ok()
        })
        .collect();
    if user_pks.is_empty() {
        debug!("No users need homeserver resolution");
        HS_RESOLVER_METRICS.run_total.record(0, &[]);
        HS_RESOLVER_METRICS.run_failed.record(0, &[]);
        // Empty runs cannot change the mapping counts, but the gauges still
        // need a first value after startup, which may otherwise be up to a
        // TTL away if every mapping is still fresh. Skip it on shutdown, as
        // the non-empty path does.
        if !HS_RESOLVER_METRICS.gauges_populated() && !*shutdown_rx.borrow() {
            refresh_mapping_gauges().await;
        }
        HS_RESOLVER_METRICS.record_heartbeat();
        return Ok(());
    }

    let total = user_pks.len() as u64;
    debug!(user_count = total, "Resolving homeservers");

    let mut failed = 0u64;
    let mut processed = 0u64;
    let mut shutting_down = false;

    // As of pubky 0.7.0 parallel resolution is possible but unreliable. This was tried:
    // - with the singleton Pubky client (up to 10% unresolved nodes with 10 req. in parallel)
    // - with a relay-only Pubky client (up to 95% unresolved nodes with 10 req. in parallel)
    // "unresolved nodes" = no HS was found by the resolver for users with a known HS.
    //
    // The most reliable method remains sequential querying.
    //
    // To minimize the chance that User PKs are too close to each other and therefore might hit
    // the same DHT node, which can cause that node to interpret this as spammy requests and therefore
    // fail / refuse to resolve some of the queries, we order the User PKs such that every new query lands
    // as far as possible from all previous queries in the PK keyspace.
    //
    // To achieve this, we use bisection ordering.
    for user_pk in bisection_order_user_pks(user_pks) {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                info!(processed, total, "Shutdown detected; HS resolver stopping");
                shutting_down = true;
                break;
            }
            result = resolve_user(resolver, &user_pk) => {
                let user_id = user_pk.z32();
                processed += 1;
                let (outcome, mapping) = match result {
                    // Graph read or write failed: a Neo4j problem, not a resolution one.
                    Err(e) => {
                        warn!(%user_id, error = %e, "Failed to read or update HS mapping");
                        (Outcome::Error, None)
                    }
                    Ok(resolution) => {
                        match resolution {
                            Resolution::Unbound => unbound_backoff.record_unbound(
                                &user_id,
                                Instant::now(),
                                Duration::from_millis(ttl_ms),
                            ),
                            Resolution::LookupFailed { .. } => {}
                            _ => unbound_backoff.clear(&user_id),
                        }
                        if let Some(reason) = resolution.newly_stale() {
                            HS_RESOLVER_METRICS.marked_stale.add(1, &[reason.attribute()]);
                        }
                        if resolution.ignored_older() {
                            HS_RESOLVER_METRICS.ignored_older_record.add(1, &[]);
                        }
                        let outcome = resolution.outcome();
                        if outcome == Outcome::Unresolved {
                            warn!(%user_id, "PKDNS lookup found no HS");
                        }
                        (outcome, Some(resolution.mapping()))
                    }
                };
                // Anything short of a resolved HS is a failure for the run summary.
                if outcome != Outcome::Resolved {
                    failed += 1;
                }
                HS_RESOLVER_METRICS.resolutions.add(
                    1,
                    &[
                        KeyValue::new("outcome", outcome.as_str()),
                        mapping_attribute(mapping),
                    ],
                );
                HS_RESOLVER_METRICS.record_heartbeat();
            }
        }
    }

    HS_RESOLVER_METRICS.run_total.record(total, &[]);
    HS_RESOLVER_METRICS.run_failed.record(failed, &[]);
    if !shutting_down {
        // Don't hold up shutdown with a graph scan; the next run refreshes the gauges.
        refresh_mapping_gauges().await;
    }
    HS_RESOLVER_METRICS.record_heartbeat();

    Ok(())
}

/// Refreshes the population gauges from the graph.
///
/// A failed count is logged but does not fail the run: the metrics are an
/// observer of the resolver, not part of it.
async fn refresh_mapping_gauges() {
    match count_mappings().await {
        Ok(counts) => HS_RESOLVER_METRICS.record_mapping_counts(counts),
        Err(e) => warn!(error = %e, "Failed to count homeserver mappings"),
    }
}

// Bisection ordering sorts the User PKs such that every new PK is as far as possible from all
// previously queried PKs in the keyspace.
//
// The algorithm:
//   1. Sort all PKs lexicographically.
//   2. Reorder via BFS over the implicit binary-search-tree layout of the sorted array:
//      emit the midpoint of each interval, then recurse into left and right halves.
//
// For a sorted array [K0..=K7] this produces [K4, K2, K6, K1, K3, K5, K7, K0], ensuring
// each successive query lands as far as possible from all previous ones in the keyspace.
fn bisection_order_user_pks(unsorted_pks: Vec<PublicKey>) -> Vec<PublicKey> {
    let mut sorted_pks = unsorted_pks;
    sorted_pks.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));

    let n = sorted_pks.len();
    let mut bisection_result = Vec::with_capacity(n);
    // Each entry is a half-open interval [lo, hi) of the sorted slice to process.
    let mut queue = std::collections::VecDeque::new();
    if n > 0 {
        queue.push_back((0usize, n));
    }
    while let Some((lo, hi)) = queue.pop_front() {
        if lo >= hi {
            continue;
        }
        let mid = lo + (hi - lo) / 2;
        bisection_result.push(sorted_pks[mid].clone());
        queue.push_back((lo, mid));
        queue.push_back((mid + 1, hi));
    }
    bisection_result
}

/// Fetches user IDs whose homeserver mapping is stale or missing.
///
/// A mapping is considered stale when its `resolved_at` timestamp is older
/// than `ttl_ms` milliseconds ago.
async fn get_users_needing_resolution(ttl_ms: u64) -> GraphResult<Vec<String>> {
    let query = queries::get::get_users_needing_hs_resolution(ttl_ms);
    let maybe_user_ids = fetch_key_from_graph(query, "user_ids").await?;
    Ok(maybe_user_ids.unwrap_or_default())
}

/// Why a user's `HOSTED_BY` mapping was marked stale.
///
/// Exported as the `reason` attribute of the `marked_stale` counter. Both are
/// records the key holder signed; a lookup that finds no record marks nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaleReason {
    /// The record names no homeserver.
    Unresolved,
    /// The record names a homeserver different from the stored one.
    HsChanged,
}

impl StaleReason {
    fn attribute(self) -> KeyValue {
        let reason = match self {
            Self::Unresolved => "unresolved",
            Self::HsChanged => "hs_changed",
        };
        KeyValue::new("reason", reason)
    }
}

/// State of a user's stored `HOSTED_BY` mapping before a resolution.
///
/// Exported as the `mapping` attribute of the `resolutions` counter. Unbound
/// users with no published record are re-resolved on every tick, so only
/// resolutions of previously `active` mappings carry an outage signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MappingState {
    /// No `HOSTED_BY` edge yet.
    Unbound,
    /// Bound and not stale.
    Active,
    /// Bound and already marked stale.
    Stale,
}

impl MappingState {
    fn of(stored: &Option<UserHomeserverMapping>) -> Self {
        match stored {
            None => Self::Unbound,
            Some(mapping) if mapping.stale => Self::Stale,
            Some(_) => Self::Active,
        }
    }
}

/// `mapping` attribute of the `resolutions` counter. `None` is exported as
/// `unknown`: the graph read or write failed before the state was known.
fn mapping_attribute(mapping: Option<MappingState>) -> KeyValue {
    let mapping = match mapping {
        Some(MappingState::Unbound) => "unbound",
        Some(MappingState::Active) => "active",
        Some(MappingState::Stale) => "stale",
        None => "unknown",
    };
    KeyValue::new("mapping", mapping)
}

/// How a resolution ended, as exported in the `outcome` attribute of the
/// `resolutions` counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// PKDNS returned a homeserver.
    Resolved,
    /// PKDNS returned none; on pubky 0.9.3 DHT and relay failures surface this way too.
    Unresolved,
    /// The lookup failed (a transport error on pubky 0.10+, or an answer signed by
    /// another key, refused on any version) or the graph read/write failed.
    Error,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::Unresolved => "unresolved",
            Self::Error => "error",
        }
    }
}

/// What resolving one user did to its `HOSTED_BY` mapping.
///
/// One variant per reachable case, so the metric labels below are exhaustive
/// matches and a new case forces a labelling decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolution {
    /// No edge and nothing published; graph untouched.
    Unbound,
    /// No edge before; bound to the published HS now.
    Bound,
    /// Published HS matches the stored one; stale flag cleared.
    Confirmed { was_stale: bool },
    /// The record names no HS or another one; stale flag set.
    Diverged {
        reason: StaleReason,
        was_stale: bool,
    },
    /// Bound, and no record was found: nothing is known, so the mapping, its
    /// flag and its record stand; only `resolved_at` is refreshed.
    NoRecord { was_stale: bool },
    /// The record is older than the one the mapping was applied from; the
    /// mapping, its flag and its record stand; only `resolved_at` is refreshed.
    IgnoredOlder {
        was_stale: bool,
        /// Whether the ignored record named a homeserver.
        names_homeserver: bool,
    },
    /// The lookup itself failed (a transport error on pubky 0.10+, or an answer
    /// signed by another key, refused on any version); graph untouched.
    LookupFailed { mapping: MappingState },
}

impl Resolution {
    /// `outcome` label: whether PKDNS returned a homeserver.
    fn outcome(self) -> Outcome {
        match self {
            Self::Bound
            | Self::Confirmed { .. }
            | Self::IgnoredOlder {
                names_homeserver: true,
                ..
            } => Outcome::Resolved,
            Self::Diverged {
                reason: StaleReason::HsChanged,
                ..
            } => Outcome::Resolved,
            Self::Unbound
            | Self::NoRecord { .. }
            | Self::IgnoredOlder {
                names_homeserver: false,
                ..
            }
            | Self::Diverged {
                reason: StaleReason::Unresolved,
                ..
            } => Outcome::Unresolved,
            Self::LookupFailed { .. } => Outcome::Error,
        }
    }

    /// `mapping` label: the stored mapping's state before this resolution.
    fn mapping(self) -> MappingState {
        match self {
            Self::Unbound | Self::Bound => MappingState::Unbound,
            Self::Confirmed { was_stale: true }
            | Self::Diverged {
                was_stale: true, ..
            }
            | Self::NoRecord { was_stale: true }
            | Self::IgnoredOlder {
                was_stale: true, ..
            } => MappingState::Stale,
            Self::Confirmed { was_stale: false }
            | Self::Diverged {
                was_stale: false, ..
            }
            | Self::NoRecord { was_stale: false }
            | Self::IgnoredOlder {
                was_stale: false, ..
            } => MappingState::Active,
            Self::LookupFailed { mapping } => mapping,
        }
    }

    /// Set when the mapping flipped from active to stale in this resolution.
    /// Users that were already stale do not count again, so a sustained stale
    /// population does not mask a new wave of transitions.
    fn newly_stale(self) -> Option<StaleReason> {
        match self {
            Self::Diverged {
                reason,
                was_stale: false,
            } => Some(reason),
            _ => None,
        }
    }

    /// Set when the record was older than the one the mapping was applied
    /// from: the case the `ignored_older_record` counter counts.
    fn ignored_older(self) -> bool {
        matches!(self, Self::IgnoredOlder { .. })
    }
}

/// Resolves a single user's HS and persists the HOSTED_BY relationship.
///
/// A failed lookup is reported as a [`Resolution`] and leaves the graph
/// untouched; only graph errors are returned as `Err`.
async fn resolve_user(
    resolver: &dyn PkdnsHomeserverResolver,
    user_pk: &PublicKey,
) -> Result<Resolution, DynError> {
    let user_id = user_pk.z32();

    // Read the stored mapping first so a failed lookup can still be attributed
    // to the mapping state it would have affected.
    let stored_mapping = get_user_homeserver(&user_id).await?;

    let record = match resolver.resolve_own_record(user_pk).await {
        Ok(record) => record,
        Err(e) => {
            warn!(%user_id, error = %e, "PKDNS lookup failed");
            return Ok(Resolution::LookupFailed {
                mapping: MappingState::of(&stored_mapping),
            });
        }
    };

    let resolution = match (&stored_mapping, &record) {
        // Nothing published. The caller logs it and applies the unbound backoff.
        (None, PkdnsRecord::Missing) => Resolution::Unbound,

        (None, PkdnsRecord::Published(_)) => match (record.homeserver(), record.stored()) {
            (Some(resolved_hs_id), Some(stored_record)) => {
                set_user_homeserver_from_record(&user_id, &resolved_hs_id, &stored_record).await?;
                debug!(%user_id, homeserver = %resolved_hs_id, "HS mapping created");
                Resolution::Bound
            }
            _ => Resolution::Unbound,
        },

        // No record says nothing: on pubky 0.9.3 a failed lookup looks the
        // same. The mapping, its flag and its record stand.
        (Some(stored), PkdnsRecord::Missing) => {
            set_user_homeserver_stale(&user_id, stored.stale, None).await?;
            debug!(%user_id, "No PKDNS record found; HS mapping left as it is");
            Resolution::NoRecord {
                was_stale: stored.stale,
            }
        }

        // Already bound to a HS: toggle the stale flag instead of switching.
        // The record is kept on the edge either way, as what the key holder
        // published.
        (Some(stored), record) => {
            let stored_record = record.stored();

            // A record older than the one the mapping was applied from is a
            // replay or a lagging answer: it changes nothing, whatever it names.
            let older = stored_record
                .as_ref()
                .zip(stored.record_ts)
                .is_some_and(|(record, clock)| record.timestamp < clock);
            if older {
                set_user_homeserver_stale(&user_id, stored.stale, None).await?;
                warn!(%user_id, "PKDNS record is older than the one applied; ignored");
                return Ok(Resolution::IgnoredOlder {
                    was_stale: stored.stale,
                    names_homeserver: record.homeserver().is_some(),
                });
            }

            match record.homeserver() {
                Some(resolved_hs_id) if resolved_hs_id.as_ref() == stored.hs_id => {
                    set_user_homeserver_stale(&user_id, false, stored_record.as_ref()).await?;
                    debug!(%user_id, homeserver = %stored.hs_id, "HS mapping still active");
                    Resolution::Confirmed {
                        was_stale: stored.stale,
                    }
                }

                // HS switching is not fully implemented, so the bound HS is never changed once set
                resolved => {
                    set_user_homeserver_stale(&user_id, true, stored_record.as_ref()).await?;
                    warn!(
                        %user_id,
                        stored_homeserver = %stored.hs_id,
                        "User homeserver changed or was removed; switching unsupported, mapping marked stale"
                    );
                    Resolution::Diverged {
                        reason: match resolved {
                            None => StaleReason::Unresolved,
                            Some(_) => StaleReason::HsChanged,
                        },
                        was_stale: stored.stale,
                    }
                }
            }
        }
    };

    Ok(resolution)
}

/// A user's stored `HOSTED_BY` mapping, as returned by [`get_user_homeserver`].
#[derive(Debug, PartialEq, Eq)]
struct UserHomeserverMapping {
    /// The homeserver ID bound to the user.
    hs_id: String,
    /// Whether the `HOSTED_BY` relationship is marked stale.
    stale: bool,
    /// The timestamp of the record the mapping was last applied from, if any.
    record_ts: Option<i64>,
}

/// Returns the user's stored homeserver mapping, if any.
async fn get_user_homeserver(user_id: &str) -> GraphResult<Option<UserHomeserverMapping>> {
    let query = queries::get::get_user_homeserver(user_id);
    let Some(row) = fetch_row_from_graph(query).await? else {
        return Ok(None);
    };
    Ok(Some(UserHomeserverMapping {
        hs_id: row.get("homeserver_id")?,
        stale: row.get("stale")?,
        record_ts: row.get("record_ts")?,
    }))
}

/// Population counts over users with a `HOSTED_BY` mapping, deleted or not.
#[derive(Debug, Default)]
struct MappingCounts {
    /// Users bound to a homeserver.
    mapped: u64,
    /// Subset of `mapped` whose mapping is marked stale.
    stale: u64,
}

/// Counts users with a `HOSTED_BY` mapping and how many of them are stale.
async fn count_mappings() -> GraphResult<MappingCounts> {
    let query = queries::get::count_user_homeserver_mappings();
    let Some(row) = fetch_row_from_graph(query).await? else {
        return Ok(MappingCounts::default());
    };
    Ok(MappingCounts {
        mapped: row.get("mapped_users")?,
        stale: row.get("stale_users")?,
    })
}

/// Returns all user IDs hosted on a given homeserver.
pub async fn get_user_ids_by_homeserver(hs_id: &str) -> GraphResult<Vec<String>> {
    let query = queries::get::get_active_users_by_homeserver(hs_id);
    let maybe_user_ids = fetch_key_from_graph(query, "user_ids").await?;
    Ok(maybe_user_ids.unwrap_or_default())
}

struct HsResolverMetrics {
    run_total: Histogram<u64>,
    run_failed: Histogram<u64>,
    /// PKDNS resolutions, labelled by `outcome` in {resolved, unresolved, error}
    /// and `mapping` in {unbound, active, stale, unknown}. Incremented per user
    /// rather than per run so a failing share is visible while a long run is
    /// still in progress. `mapping="unknown"` means a graph read or write failed;
    /// those are Neo4j incidents, visible via `neo4j.query.errors`, and are kept
    /// out of the `mapping="active"` onset ratio on purpose.
    resolutions: Counter<u64>,
    /// Users whose `HOSTED_BY` mapping flipped from active to stale, labelled
    /// by [`StaleReason`]. Only the transition is counted, so a sustained stale
    /// population does not mask a new wave.
    marked_stale: Counter<u64>,
    /// PKDNS records older than the one the mapping was applied from: replays
    /// or lagging answers, never applied.
    ignored_older_record: Counter<u64>,
    /// Users with a `HOSTED_BY` mapping, deleted ones included; denominator
    /// for `stale_users`.
    mapped_users: Gauge<u64>,
    /// Subset of `mapped_users` whose mapping is currently stale. Refreshed
    /// after every run that processed users, which are the runs that can change it.
    stale_users: Gauge<u64>,
    /// Whether the population gauges have been recorded since startup.
    gauges_populated: AtomicBool,
    /// Unix time of the last user handled or run finished. Stamped per user so
    /// a long run keeps reporting while a single hung lookup does not; gauges
    /// otherwise keep exporting their last value for as long as the process lives.
    heartbeat: Gauge<u64>,
}

impl HsResolverMetrics {
    fn new() -> Self {
        let meter = global::meter("hs-resolver-meter");

        Self {
            run_total: meter
                .u64_histogram("nexus.task.hs-resolver.total")
                .with_description("Number of attempted HS resolutions in each resolver run")
                .build(),
            run_failed: meter
                .u64_histogram("nexus.task.hs-resolver.failed")
                .with_description("Number of failed HS resolutions in each resolver run")
                .build(),
            resolutions: meter
                .u64_counter("nexus.task.hs-resolver.resolutions")
                .with_description("PKDNS homeserver resolutions, by outcome")
                .build(),
            marked_stale: meter
                .u64_counter("nexus.task.hs-resolver.marked_stale")
                .with_description("Users whose homeserver mapping transitioned to stale, by reason")
                .build(),
            ignored_older_record: meter
                .u64_counter("nexus.task.hs-resolver.ignored_older_record")
                .with_description(
                    "PKDNS records older than the one the mapping was applied from, never applied",
                )
                .build(),
            mapped_users: meter
                .u64_gauge("nexus.task.hs-resolver.mapped_users")
                .with_description("Users with a homeserver mapping")
                .build(),
            stale_users: meter
                .u64_gauge("nexus.task.hs-resolver.stale_users")
                .with_description("Users whose homeserver mapping is currently stale")
                .build(),
            heartbeat: meter
                .u64_gauge("nexus.task.hs-resolver.heartbeat_timestamp")
                .with_description("Unix time of the resolver's most recent progress")
                .with_unit("s")
                .build(),
            gauges_populated: AtomicBool::new(false),
        }
    }

    fn record_mapping_counts(&self, counts: MappingCounts) {
        self.mapped_users.record(counts.mapped, &[]);
        self.stale_users.record(counts.stale, &[]);
        self.gauges_populated.store(true, Ordering::Relaxed);
    }

    fn gauges_populated(&self) -> bool {
        self.gauges_populated.load(Ordering::Relaxed)
    }

    fn record_heartbeat(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        self.heartbeat.record(now, &[]);
    }
}

// TODO Move tests to separate module? (switch to WatcherTest::setup())
#[cfg(test)]
mod tests {
    use super::*;
    use nexus_common::db::graph::Query;
    use nexus_common::db::{exec_single_row, PubkyClientError, PubkyClientResult};
    use nexus_common::models::user::{set_user_homeserver, StoredRecord};
    use nexus_common::types::DynError;
    use nexus_common::utils::test_utils::{random_pk, random_pubky_id, signed_packet_naming};
    use nexus_common::{StackConfig, StackManager};
    use pubky::Keypair;
    use pubky_social_specs::PubkyId;

    async fn setup() -> Result<(), DynError> {
        StackManager::setup(&StackConfig::default()).await
    }

    /// Resolver stub returning a fixed PKDNS record, so `resolve_user` can be
    /// driven without touching the DHT.
    struct MockResolver {
        record: PkdnsRecord,
    }

    impl MockResolver {
        /// A record signed by `keypair` at `timestamp`, naming `homeserver` or none.
        fn signed_by(keypair: &Keypair, homeserver: Option<&PubkyId>, timestamp: u64) -> Self {
            Self {
                record: PkdnsRecord::Published(signed_packet_naming(
                    keypair, homeserver, timestamp,
                )),
            }
        }

        /// No record found.
        fn missing() -> Self {
            Self {
                record: PkdnsRecord::Missing,
            }
        }
    }

    #[async_trait::async_trait]
    impl PkdnsHomeserverResolver for MockResolver {
        async fn resolve_record(&self, _user_pk: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
            Ok(self.record.clone())
        }
    }

    /// Resolver stub whose lookups always fail, as transport errors do on pubky 0.10+.
    struct FailingResolver;

    #[async_trait::async_trait]
    impl PkdnsHomeserverResolver for FailingResolver {
        async fn resolve_record(&self, _user_pk: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
            Err(PubkyClientError::RequestFailed {
                message: "dht unreachable".into(),
            })
        }
    }

    /// Helper: create a User node in the graph
    async fn create_test_user(user_id: &str) -> GraphResult<()> {
        let query = Query::new(
            "create_test_user",
            "MERGE (u:User {id: $id})
             SET u.name = 'test', u.indexed_at = 0
             RETURN u;",
        )
        .param("id", user_id);
        exec_single_row(query).await
    }

    /// Helper: clean up test data
    async fn cleanup_test_user(user_id: &str) -> GraphResult<()> {
        let query = queries::del::delete_user(user_id);
        exec_single_row(query).await
    }

    /// Backdates the user's mapping two hours, so the user is due for resolution.
    async fn backdate_resolved_at(user_id: &str) -> Result<(), DynError> {
        let backdate_query = Query::new(
            "backdate_hs_mapping",
            "MATCH (u:User {id: $user_id})-[r:HOSTED_BY]->(:Homeserver)
             SET r.resolved_at = timestamp() - 7200000",
        )
        .param("user_id", user_id);
        exec_single_row(backdate_query).await?;
        Ok(())
    }

    /// Helper: the PKDNS record kept on the user's `HOSTED_BY` edge, if any.
    async fn stored_record(user_id: &str) -> Result<Option<StoredRecord>, DynError> {
        let query = Query::new(
            "stored_hs_record",
            "MATCH (u:User {id: $user_id})-[r:HOSTED_BY]->(:Homeserver)
             RETURN r.record AS packet, r.record_ts AS timestamp",
        )
        .param("user_id", user_id.to_string());
        let Some(row) = fetch_row_from_graph(query).await? else {
            return Ok(None);
        };
        let packet: Option<String> = row.get("packet")?;
        let timestamp: Option<i64> = row.get("timestamp")?;
        Ok(packet
            .zip(timestamp)
            .map(|(packet, timestamp)| StoredRecord { packet, timestamp }))
    }

    #[tokio_shared_rt::test(shared)]
    async fn test_set_user_homeserver_graph_query() -> Result<(), DynError> {
        setup().await?;

        let user_id = "hs_resolver_test_user_001";
        let hs_id_a = "hs_resolver_test_hs_aaa";
        let hs_id_b = "hs_resolver_test_hs_bbb";

        create_test_user(user_id).await?;

        // Set initial homeserver
        let query = queries::put::set_user_homeserver(user_id, hs_id_a, None);
        exec_single_row(query).await?;

        // Switch to a different homeserver
        let query = queries::put::set_user_homeserver(user_id, hs_id_b, None);
        exec_single_row(query).await?;

        // Cleanup
        cleanup_test_user(user_id).await?;

        Ok(())
    }

    #[tokio_shared_rt::test(shared)]
    async fn test_set_user_homeserver_idempotent() -> Result<(), DynError> {
        setup().await?;

        let user_id = "hs_resolver_test_user_noop";
        let hs_id = "hs_resolver_test_hs_noop";

        create_test_user(user_id).await?;

        // Set homeserver for the first time
        let query = queries::put::set_user_homeserver(user_id, hs_id, None);
        exec_single_row(query).await?;

        // Set same homeserver again (should reuse HS, e.g. not create any orphan HS)
        let query = queries::put::set_user_homeserver(user_id, hs_id, None);
        exec_single_row(query).await?;

        // Cleanup
        cleanup_test_user(user_id).await?;

        Ok(())
    }

    #[tokio_shared_rt::test(shared)]
    async fn test_get_users_needing_resolution_ttl() -> Result<(), DynError> {
        setup().await?;

        let user_fresh = "ttl_test_user_fresh";
        let user_stale = "ttl_test_user_stale";
        let user_no_hs = "ttl_test_user_no_hs";
        let user_deleted = "ttl_test_user_deleted";
        let hs_id = "ttl_test_hs";

        create_test_user(user_fresh).await?;
        create_test_user(user_stale).await?;
        create_test_user(user_no_hs).await?;
        create_test_user(user_deleted).await?;

        // Give user_fresh a recently resolved mapping
        set_user_homeserver(user_fresh, hs_id).await?;

        // Give user_stale a mapping with an old resolved_at (1 hour ago)
        let stale_query = Query::new(
            "set_stale_hs",
            "MATCH (u:User {id: $user_id})
             MERGE (hs:Homeserver {id: $hs_id})
             MERGE (u)-[r:HOSTED_BY]->(hs)
             SET r.resolved_at = timestamp() - 7200000",
        )
        .param("user_id", user_stale)
        .param("hs_id", hs_id);
        exec_single_row(stale_query).await?;

        // user_deleted is tombstoned with an expired mapping: the sweep keeps
        // re-resolving their record, so it still notices a switch they
        // publish after the delete.
        let deleted_query = Query::new(
            "tombstone_ttl_test_user",
            "MATCH (u:User {id: $user_id})
             MERGE (hs:Homeserver {id: $hs_id})
             MERGE (u)-[r:HOSTED_BY]->(hs)
             SET u.deleted = true, r.resolved_at = timestamp() - 7200000",
        )
        .param("user_id", user_deleted)
        .param("hs_id", hs_id);
        exec_single_row(deleted_query).await?;

        // user_no_hs has no HOSTED_BY at all

        // With a 1-hour TTL: user_fresh should be skipped, user_stale and user_no_hs returned
        let mut needing = get_users_needing_resolution(3_600_000).await?;
        needing.sort();

        assert!(
            !needing.contains(&user_fresh.to_string()),
            "Recently resolved user should be skipped"
        );
        assert!(
            needing.contains(&user_stale.to_string()),
            "Stale user should need resolution"
        );
        assert!(
            needing.contains(&user_no_hs.to_string()),
            "User without HOSTED_BY should need resolution"
        );
        assert!(
            needing.contains(&user_deleted.to_string()),
            "Deleted user should stay in the sweep"
        );

        // Cleanup
        cleanup_test_user(user_fresh).await?;
        cleanup_test_user(user_stale).await?;
        cleanup_test_user(user_no_hs).await?;
        cleanup_test_user(user_deleted).await?;

        Ok(())
    }

    #[tokio_shared_rt::test(shared)]
    async fn test_get_user_ids_by_homeserver() -> Result<(), DynError> {
        setup().await?;

        let user_a = "hs_users_test_user_aaa";
        let user_b = "hs_users_test_user_bbb";
        let user_c = "hs_users_test_user_ccc";
        let hs_one = "hs_users_test_hs_one";
        let hs_two = "hs_users_test_hs_two";

        create_test_user(user_a).await?;
        create_test_user(user_b).await?;
        create_test_user(user_c).await?;

        // Host user_a and user_b on hs_one, user_c on hs_two
        set_user_homeserver(user_a, hs_one).await?;
        set_user_homeserver(user_b, hs_one).await?;
        set_user_homeserver(user_c, hs_two).await?;

        // Query users on hs_one
        let mut users = get_user_ids_by_homeserver(hs_one).await?;
        users.sort();
        assert_eq!(users, vec![user_a, user_b]);

        // Query users on hs_two
        let users = get_user_ids_by_homeserver(hs_two).await?;
        assert_eq!(users, vec![user_c]);

        // Query unknown HS returns empty
        let users = get_user_ids_by_homeserver("nonexistent_hs").await?;
        assert!(users.is_empty());

        // Cleanup
        cleanup_test_user(user_a).await?;
        cleanup_test_user(user_b).await?;
        cleanup_test_user(user_c).await?;

        Ok(())
    }

    #[tokio_shared_rt::test(shared)]
    async fn test_get_user_homeserver() -> Result<(), DynError> {
        setup().await?;

        let user_id = random_pk().z32();
        let hs_id = random_pk().z32();

        create_test_user(&user_id).await?;

        // No HOSTED_BY edge yet
        assert_eq!(get_user_homeserver(&user_id).await?, None);

        // After assignment the current homeserver is returned and not stale
        set_user_homeserver(&user_id, &hs_id).await?;
        assert_eq!(
            get_user_homeserver(&user_id).await?,
            Some(UserHomeserverMapping {
                hs_id: hs_id.to_string(),
                stale: false,
                record_ts: None,
            })
        );

        // Marking the mapping stale is reflected in the next lookup
        set_user_homeserver_stale(&user_id, true, None).await?;
        assert_eq!(
            get_user_homeserver(&user_id).await?,
            Some(UserHomeserverMapping {
                hs_id: hs_id.to_string(),
                stale: true,
                record_ts: None,
            })
        );

        cleanup_test_user(&user_id).await?;

        Ok(())
    }

    /// First-time resolution stores whatever the DHT resolves.
    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_first_time_sets_homeserver() -> Result<(), DynError> {
        setup().await?;

        let user = Keypair::random();
        let user_pk = user.public_key();
        let user_id = user_pk.z32();
        let hs_id = random_pubky_id();

        create_test_user(&user_id).await?;

        let outcome =
            resolve_user(&MockResolver::signed_by(&user, Some(&hs_id), 10), &user_pk).await?;
        assert_eq!(outcome, Resolution::Bound);

        assert_eq!(
            get_user_homeserver(&user_id).await?,
            Some(UserHomeserverMapping {
                hs_id: hs_id.to_string(),
                stale: false,
                record_ts: Some(10),
            })
        );
        assert!(get_user_ids_by_homeserver(&hs_id).await?.contains(&user_id));

        cleanup_test_user(&user_id).await?;

        Ok(())
    }

    /// An unknown moderator is ingested and bound from the record it publishes.
    #[tokio_shared_rt::test(shared)]
    async fn test_ingest_moderator_binds_an_unknown_moderator() -> Result<(), DynError> {
        setup().await?;

        let moderator = Keypair::random();
        let moderator_id = PubkyId::from(moderator.public_key());
        let hs_id = random_pubky_id();
        let resolver = MockResolver::signed_by(&moderator, Some(&hs_id), 10);
        let ingestor = UserIngestor::new([], Arc::new(resolver));

        ingest_moderator(&ingestor, &moderator_id).await;

        assert_eq!(
            get_user_homeserver(moderator_id.as_ref()).await?,
            Some(UserHomeserverMapping {
                hs_id: hs_id.to_string(),
                stale: false,
                record_ts: Some(10),
            })
        );

        cleanup_test_user(moderator_id.as_ref()).await?;

        Ok(())
    }

    /// A user with no stored mapping and nothing published is left alone, whether
    /// no record exists or the record names no homeserver.
    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_first_time_no_homeserver_noop() -> Result<(), DynError> {
        setup().await?;

        let user = Keypair::random();
        let user_pk = user.public_key();
        let user_id = user_pk.z32();

        create_test_user(&user_id).await?;

        for resolver in [
            MockResolver::missing(),
            MockResolver::signed_by(&user, None, 10),
        ] {
            let outcome = resolve_user(&resolver, &user_pk).await?;
            assert_eq!(outcome, Resolution::Unbound);
            assert_eq!(get_user_homeserver(&user_id).await?, None);
        }
        assert!(
            get_users_needing_resolution(3_600_000)
                .await?
                .contains(&user_id),
            "users with no HS PKDNS mapping found should be retried on every resolver run"
        );

        cleanup_test_user(&user_id).await?;

        Ok(())
    }

    /// When the published homeserver changes, the binding is kept but marked
    /// stale so the user stops being indexed; the new homeserver is never set.
    /// A user with no published homeserver is not looked up again on the next
    /// tick, while a user with a published one is unaffected.
    #[tokio_shared_rt::test(shared)]
    async fn test_run_backs_off_unbound_user() -> Result<(), DynError> {
        setup().await?;

        let user_pk = random_pk();
        let user_id = user_pk.z32();
        create_test_user(&user_id).await?;

        let resolver = CountingResolver {
            target: user_id.clone(),
            calls: Mutex::new(HashMap::new()),
        };
        let backoff = UnboundBackoff::default();
        let (_tx, mut rx) = tokio::sync::watch::channel(false);

        run(&resolver, 3_600_000, &backoff, &mut rx).await?;
        run(&resolver, 3_600_000, &backoff, &mut rx).await?;

        assert_eq!(
            resolver.calls_for(&user_pk),
            1,
            "an unbound user must wait out its backoff, not be looked up every tick"
        );

        cleanup_test_user(&user_id).await?;
        Ok(())
    }

    /// Resolver stub that publishes nothing for `target` and counts lookups per
    /// user. Every other user in the shared test graph gets a lookup error,
    /// which leaves its mapping untouched.
    struct CountingResolver {
        target: String,
        calls: Mutex<HashMap<String, usize>>,
    }

    impl CountingResolver {
        fn calls_for(&self, user_pk: &PublicKey) -> usize {
            *self.calls.lock().unwrap().get(&user_pk.z32()).unwrap_or(&0)
        }
    }

    #[async_trait::async_trait]
    impl PkdnsHomeserverResolver for CountingResolver {
        async fn resolve_record(&self, user_pk: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
            let user_id = user_pk.z32();
            *self
                .calls
                .lock()
                .unwrap()
                .entry(user_id.clone())
                .or_default() += 1;
            if user_id == self.target {
                Ok(PkdnsRecord::Missing)
            } else {
                Err(PubkyClientError::RequestFailed {
                    message: "not the user under test".into(),
                })
            }
        }
    }

    #[test]
    fn test_unbound_backoff_doubles_and_caps_at_ttl() {
        let backoff = UnboundBackoff::default();
        let ttl = Duration::from_secs(300);
        let t0 = Instant::now();
        let ids = || vec!["u".to_string()];

        assert_eq!(backoff.retain_due(ids(), t0), ids(), "never seen: due");

        backoff.record_unbound("u", t0, ttl);
        assert!(backoff
            .retain_due(ids(), t0 + Duration::from_secs(59))
            .is_empty());
        let t1 = t0 + Duration::from_secs(60);
        assert_eq!(backoff.retain_due(ids(), t1), ids(), "due after 60 s");

        backoff.record_unbound("u", t1, ttl);
        assert!(backoff
            .retain_due(ids(), t1 + Duration::from_secs(119))
            .is_empty());
        let t2 = t1 + Duration::from_secs(120);
        assert_eq!(backoff.retain_due(ids(), t2), ids(), "doubled to 120 s");

        backoff.record_unbound("u", t2, ttl);
        let t3 = t2 + Duration::from_secs(240);
        backoff.record_unbound("u", t3, ttl);
        assert!(backoff
            .retain_due(ids(), t3 + Duration::from_secs(299))
            .is_empty());
        assert_eq!(
            backoff.retain_due(ids(), t3 + ttl),
            ids(),
            "capped at the TTL, not 480 s"
        );

        backoff.clear("u");
        backoff.record_unbound("u", t3, ttl);
        assert_eq!(
            backoff.retain_due(ids(), t3 + Duration::from_secs(60)),
            ids(),
            "a resolved lookup resets the wait"
        );
    }

    #[test]
    fn test_unbound_backoff_forgets_users_no_longer_unbound() {
        let backoff = UnboundBackoff::default();
        let t0 = Instant::now();
        backoff.record_unbound("u", t0, Duration::from_secs(300));

        // "u" got bound (or deleted) elsewhere and is no longer selected.
        assert!(backoff.retain_due(vec![], t0).is_empty());
        assert!(backoff.entries.lock().unwrap().is_empty());
    }

    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_change_keeps_binding_and_marks_stale() -> Result<(), DynError> {
        setup().await?;

        let user = Keypair::random();
        let user_pk = user.public_key();
        let user_id = user_pk.z32();
        let stored_hs = random_pubky_id();
        let new_hs = random_pubky_id();

        create_test_user(&user_id).await?;
        set_user_homeserver(&user_id, &stored_hs).await?;

        // DHT now points at a different homeserver
        let outcome =
            resolve_user(&MockResolver::signed_by(&user, Some(&new_hs), 10), &user_pk).await?;
        assert_eq!(
            outcome,
            Resolution::Diverged {
                reason: StaleReason::HsChanged,
                was_stale: false,
            }
        );

        // Binding unchanged, and the user is indexed on neither homeserver
        assert_eq!(
            get_user_homeserver(&user_id).await?,
            Some(UserHomeserverMapping {
                hs_id: stored_hs.to_string(),
                stale: true,
                record_ts: Some(10),
            })
        );
        assert!(!get_user_ids_by_homeserver(&stored_hs)
            .await?
            .contains(&user_id));
        assert!(!get_user_ids_by_homeserver(&new_hs)
            .await?
            .contains(&user_id));

        // The record that marked it stale is kept on the old edge, naming the new homeserver
        let stored = stored_record(&user_id)
            .await?
            .expect("the record is on the edge");
        assert_eq!(stored.timestamp, 10);
        assert_eq!(
            PkdnsRecord::Published(stored.verify(&user_pk)?).homeserver(),
            Some(new_hs.clone())
        );

        cleanup_test_user(&user_id).await?;

        Ok(())
    }

    /// When no record is found, the mapping is left as it is and the user is
    /// still indexed: on pubky 0.9.3 an outage looks the same. `resolved_at` is
    /// refreshed, so the user waits a TTL like any other.
    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_missing_record_leaves_mapping_as_it_is() -> Result<(), DynError> {
        setup().await?;

        let user_pk = random_pk();
        let user_id = user_pk.z32();
        let stored_hs = random_pubky_id();

        create_test_user(&user_id).await?;
        set_user_homeserver(&user_id, &stored_hs).await?;
        backdate_resolved_at(&user_id).await?;

        let outcome = resolve_user(&MockResolver::missing(), &user_pk).await?;
        assert_eq!(outcome, Resolution::NoRecord { was_stale: false });
        assert!(
            !get_users_needing_resolution(3_600_000)
                .await?
                .contains(&user_id),
            "resolved_at is refreshed"
        );

        assert_eq!(
            get_user_homeserver(&user_id).await?,
            Some(UserHomeserverMapping {
                hs_id: stored_hs.to_string(),
                stale: false,
                record_ts: None,
            })
        );
        assert!(get_user_ids_by_homeserver(&stored_hs)
            .await?
            .contains(&user_id));

        cleanup_test_user(&user_id).await?;

        Ok(())
    }

    /// When the DHT realigns with the stored homeserver, the stale flag clears
    /// and the user is indexed again.
    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_realign_clears_stale() -> Result<(), DynError> {
        setup().await?;

        let user = Keypair::random();
        let user_pk = user.public_key();
        let user_id = user_pk.z32();
        let stored_hs = random_pubky_id();

        create_test_user(&user_id).await?;
        set_user_homeserver(&user_id, &stored_hs).await?;
        // Start from a stale mapping
        set_user_homeserver_stale(&user_id, true, None).await?;
        assert!(!get_user_ids_by_homeserver(&stored_hs)
            .await?
            .contains(&user_id));

        // DHT points back at the stored homeserver
        let outcome = resolve_user(
            &MockResolver::signed_by(&user, Some(&stored_hs), 10),
            &user_pk,
        )
        .await?;
        assert_eq!(outcome, Resolution::Confirmed { was_stale: true });

        assert!(get_user_ids_by_homeserver(&stored_hs)
            .await?
            .contains(&user_id));

        cleanup_test_user(&user_id).await?;

        Ok(())
    }

    /// A user that is already stale is not counted as a new stale transition
    /// when the published homeserver keeps diverging. This keeps the metric
    /// sensitive to real peaks rather than a sustained stale population.
    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_already_stale_not_counted_again() -> Result<(), DynError> {
        setup().await?;

        let user = Keypair::random();
        let user_pk = user.public_key();
        let user_id = user_pk.z32();
        let stored_hs = random_pubky_id();
        let new_hs = random_pubky_id();

        create_test_user(&user_id).await?;
        set_user_homeserver(&user_id, &stored_hs).await?;
        set_user_homeserver_stale(&user_id, true, None).await?;

        let outcome =
            resolve_user(&MockResolver::signed_by(&user, Some(&new_hs), 10), &user_pk).await?;
        assert_eq!(
            outcome,
            Resolution::Diverged {
                reason: StaleReason::HsChanged,
                was_stale: true,
            }
        );

        cleanup_test_user(&user_id).await?;

        Ok(())
    }

    /// The edge keeps the record it was last applied from: a write without one
    /// leaves it, a replaced edge starts without one.
    #[tokio_shared_rt::test(shared)]
    async fn test_mapping_keeps_the_record_it_was_applied_from() -> Result<(), DynError> {
        setup().await?;

        let user = Keypair::random();
        let user_id = user.public_key().z32();
        let hs_id = random_pubky_id();
        let other_hs = random_pubky_id();
        let record_10 = StoredRecord::try_from(&signed_packet_naming(&user, Some(&hs_id), 10))?;
        let record_5 = StoredRecord::try_from(&signed_packet_naming(&user, Some(&hs_id), 5))?;
        create_test_user(&user_id).await?;

        set_user_homeserver(&user_id, &hs_id).await?;
        assert_eq!(
            stored_record(&user_id).await?,
            None,
            "bound without a record"
        );

        set_user_homeserver_stale(&user_id, false, Some(&record_10)).await?;
        assert_eq!(stored_record(&user_id).await?, Some(record_10.clone()));

        set_user_homeserver(&user_id, &hs_id).await?;
        set_user_homeserver_stale(&user_id, true, None).await?;
        assert_eq!(
            stored_record(&user_id).await?,
            Some(record_10),
            "writes without a record leave the stored one"
        );

        set_user_homeserver_from_record(&user_id, &hs_id, &record_5).await?;
        assert_eq!(
            stored_record(&user_id).await?,
            Some(record_5),
            "the edge keeps the record last applied, whatever its timestamp"
        );

        set_user_homeserver(&user_id, &other_hs).await?;
        assert_eq!(
            stored_record(&user_id).await?,
            None,
            "a replaced edge starts without a record"
        );

        cleanup_test_user(&user_id).await?;
        Ok(())
    }

    /// Every resolution that has a record keeps it on the edge, and the stored
    /// record verifies as the user's own signed packet. A record naming no
    /// homeserver marks the mapping stale; a missing record leaves the flag and
    /// the stored record.
    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_keeps_the_record_on_the_edge() -> Result<(), DynError> {
        setup().await?;

        let user = Keypair::random();
        let user_pk = user.public_key();
        let user_id = user_pk.z32();
        let hs_id = random_pubky_id();
        create_test_user(&user_id).await?;

        let outcome =
            resolve_user(&MockResolver::signed_by(&user, Some(&hs_id), 10), &user_pk).await?;
        assert_eq!(outcome, Resolution::Bound);
        let stored = stored_record(&user_id)
            .await?
            .expect("the record is on the edge");
        assert_eq!(stored.timestamp, 10);
        let packet = stored.verify(&user_pk)?;
        assert_eq!(
            PkdnsRecord::Published(packet).homeserver(),
            Some(hs_id.clone())
        );

        let outcome =
            resolve_user(&MockResolver::signed_by(&user, Some(&hs_id), 20), &user_pk).await?;
        assert_eq!(outcome, Resolution::Confirmed { was_stale: false });
        assert_eq!(
            stored_record(&user_id).await?.map(|r| r.timestamp),
            Some(20)
        );

        let outcome = resolve_user(&MockResolver::signed_by(&user, None, 30), &user_pk).await?;
        assert_eq!(
            outcome,
            Resolution::Diverged {
                reason: StaleReason::Unresolved,
                was_stale: false,
            }
        );
        assert_eq!(
            stored_record(&user_id).await?.map(|r| r.timestamp),
            Some(30)
        );

        let outcome = resolve_user(&MockResolver::missing(), &user_pk).await?;
        assert_eq!(outcome, Resolution::NoRecord { was_stale: true });
        assert!(
            get_user_homeserver(&user_id)
                .await?
                .is_some_and(|m| m.stale),
            "a missing record leaves a stale mapping stale"
        );
        assert_eq!(
            stored_record(&user_id).await?.map(|r| r.timestamp),
            Some(30),
            "a missing record leaves the stored one"
        );

        cleanup_test_user(&user_id).await?;
        Ok(())
    }

    /// A record older than the one the mapping was applied from changes
    /// nothing, whatever it names; the same record again, or a newer one, is
    /// applied.
    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_ignores_record_older_than_the_applied_one() -> Result<(), DynError> {
        setup().await?;

        let user = Keypair::random();
        let user_pk = user.public_key();
        let user_id = user_pk.z32();
        let stored_hs = random_pubky_id();
        let other_hs = random_pubky_id();
        let resolve = |hs: Option<&PubkyId>, ts| {
            let resolver = MockResolver::signed_by(&user, hs, ts);
            let user_pk = user_pk.clone();
            async move { resolve_user(&resolver, &user_pk).await }
        };
        let mapping = |stale, record_ts| {
            Some(UserHomeserverMapping {
                hs_id: stored_hs.to_string(),
                stale,
                record_ts,
            })
        };
        create_test_user(&user_id).await?;

        assert_eq!(resolve(Some(&stored_hs), 20).await?, Resolution::Bound);
        backdate_resolved_at(&user_id).await?;

        let outcome = resolve(Some(&other_hs), 10).await?;
        assert_eq!(
            outcome,
            Resolution::IgnoredOlder {
                was_stale: false,
                names_homeserver: true,
            }
        );
        assert!(
            !get_users_needing_resolution(3_600_000)
                .await?
                .contains(&user_id),
            "an ignored record still refreshes resolved_at"
        );
        assert_eq!(
            get_user_homeserver(&user_id).await?,
            mapping(false, Some(20))
        );

        let outcome = resolve(None, 10).await?;
        assert_eq!(
            outcome,
            Resolution::IgnoredOlder {
                was_stale: false,
                names_homeserver: false,
            }
        );
        assert_eq!(
            get_user_homeserver(&user_id).await?,
            mapping(false, Some(20))
        );

        let outcome = resolve(Some(&stored_hs), 20).await?;
        assert_eq!(outcome, Resolution::Confirmed { was_stale: false });

        let outcome = resolve(Some(&other_hs), 30).await?;
        assert_eq!(
            outcome,
            Resolution::Diverged {
                reason: StaleReason::HsChanged,
                was_stale: false,
            }
        );

        let outcome = resolve(Some(&stored_hs), 20).await?;
        assert_eq!(
            outcome,
            Resolution::IgnoredOlder {
                was_stale: true,
                names_homeserver: true,
            },
            "an older record naming the stored homeserver does not clear the flag"
        );
        assert_eq!(
            get_user_homeserver(&user_id).await?,
            mapping(true, Some(30))
        );

        cleanup_test_user(&user_id).await?;
        Ok(())
    }

    /// A lookup answered with another key's record fails like any lookup: an
    /// unbound user stays unbound, a bound one keeps its mapping and record.
    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_refuses_another_keys_record() -> Result<(), DynError> {
        setup().await?;

        let user = Keypair::random();
        let user_pk = user.public_key();
        let user_id = user_pk.z32();
        let hs_id = random_pubky_id();
        let foreign = MockResolver::signed_by(&Keypair::random(), Some(&random_pubky_id()), 20);
        create_test_user(&user_id).await?;

        let outcome = resolve_user(&foreign, &user_pk).await?;
        assert_eq!(
            outcome,
            Resolution::LookupFailed {
                mapping: MappingState::Unbound
            }
        );
        assert_eq!(get_user_homeserver(&user_id).await?, None);

        resolve_user(&MockResolver::signed_by(&user, Some(&hs_id), 10), &user_pk).await?;
        let outcome = resolve_user(&foreign, &user_pk).await?;
        assert_eq!(
            outcome,
            Resolution::LookupFailed {
                mapping: MappingState::Active
            }
        );
        assert_eq!(
            get_user_homeserver(&user_id).await?,
            Some(UserHomeserverMapping {
                hs_id: hs_id.to_string(),
                stale: false,
                record_ts: Some(10),
            })
        );
        assert_eq!(
            stored_record(&user_id).await?.map(|r| r.timestamp),
            Some(10)
        );

        cleanup_test_user(&user_id).await?;
        Ok(())
    }

    /// A record whose timestamp does not fit the graph counts as no record: an
    /// unbound user stays unbound, a bound one keeps the record it was applied
    /// from.
    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_takes_an_unstorable_record_as_none() -> Result<(), DynError> {
        setup().await?;

        let user = Keypair::random();
        let user_pk = user.public_key();
        let user_id = user_pk.z32();
        let hs_id = random_pubky_id();
        let unstorable = MockResolver::signed_by(&user, Some(&hs_id), i64::MAX as u64 + 1);
        create_test_user(&user_id).await?;

        let outcome = resolve_user(&unstorable, &user_pk).await?;
        assert_eq!(outcome, Resolution::Unbound);
        assert_eq!(get_user_homeserver(&user_id).await?, None);

        resolve_user(&MockResolver::signed_by(&user, Some(&hs_id), 10), &user_pk).await?;
        resolve_user(&unstorable, &user_pk).await?;
        assert_eq!(
            stored_record(&user_id).await?.map(|r| r.timestamp),
            Some(10)
        );

        cleanup_test_user(&user_id).await?;
        Ok(())
    }

    /// A failed lookup is attributed to the mapping it would have affected and
    /// leaves the stored mapping untouched.
    #[tokio_shared_rt::test(shared)]
    async fn test_resolve_user_lookup_failure_leaves_mapping_untouched() -> Result<(), DynError> {
        setup().await?;

        let user_pk = random_pk();
        let user_id = user_pk.z32();
        let stored_hs = random_pubky_id();

        create_test_user(&user_id).await?;
        set_user_homeserver(&user_id, &stored_hs).await?;

        backdate_resolved_at(&user_id).await?;

        let outcome = resolve_user(&FailingResolver, &user_pk).await?;
        assert_eq!(
            outcome,
            Resolution::LookupFailed {
                mapping: MappingState::Active
            }
        );

        assert_eq!(
            get_user_homeserver(&user_id).await?,
            Some(UserHomeserverMapping {
                hs_id: stored_hs.to_string(),
                stale: false,
                record_ts: None,
            })
        );
        assert!(
            get_users_needing_resolution(3_600_000)
                .await?
                .contains(&user_id),
            "a failed lookup must not refresh resolved_at, or recovery waits a full TTL"
        );

        cleanup_test_user(&user_id).await?;

        Ok(())
    }

    /// The mapping counts feeding the gauges include a freshly stale mapping.
    ///
    /// Other tests (in this and other test binaries) create mappings and flip
    /// stale flags concurrently, so only lower bounds on the global counts and
    /// the stale <= mapped invariant are stable.
    #[tokio_shared_rt::test(shared)]
    async fn test_count_mappings() -> Result<(), DynError> {
        setup().await?;

        let user_pk = random_pk();
        let user_id = user_pk.z32();
        let stored_hs = random_pubky_id();

        create_test_user(&user_id).await?;
        set_user_homeserver(&user_id, &stored_hs).await?;
        set_user_homeserver_stale(&user_id, true, None).await?;

        let counts = count_mappings().await?;
        assert!(counts.stale >= 1);
        assert!(counts.mapped >= counts.stale);

        cleanup_test_user(&user_id).await?;

        Ok(())
    }

    /// A tombstone does not take a mapping out of the counts: the user stays bound,
    /// read and re-resolved, so the gauges keep counting them.
    ///
    /// Compares two reads of the global counts taken around the tombstone, so it
    /// runs alone (see `.config/nextest.toml`): a mapping another test creates or
    /// drops in between would move them.
    #[tokio_shared_rt::test(shared)]
    async fn test_count_mappings_keep_tombstoned_users() -> Result<(), DynError> {
        setup().await?;

        let user_id = random_pk().z32();
        create_test_user(&user_id).await?;
        set_user_homeserver(&user_id, &random_pubky_id()).await?;
        set_user_homeserver_stale(&user_id, true, None).await?;
        let before = count_mappings().await?;

        exec_single_row(
            Query::new(
                "tombstone_counted_user",
                "MATCH (u:User {id: $user_id}) SET u.deleted = true",
            )
            .param("user_id", user_id.clone()),
        )
        .await?;
        let after = count_mappings().await?;

        assert_eq!(
            after.mapped, before.mapped,
            "a tombstone took the mapping out of the count"
        );
        assert_eq!(
            after.stale, before.stale,
            "a tombstone took the mapping out of the stale count"
        );

        cleanup_test_user(&user_id).await?;

        Ok(())
    }

    /// Every variant maps to a bounded, intended label set.
    #[test]
    fn test_resolution_labels() {
        use MappingState::{Active, Stale, Unbound};
        use StaleReason::{HsChanged, Unresolved};

        let diverged = |reason, was_stale| Resolution::Diverged { reason, was_stale };
        let cases = [
            (Resolution::Unbound, Outcome::Unresolved, Unbound, None),
            (Resolution::Bound, Outcome::Resolved, Unbound, None),
            (
                Resolution::Confirmed { was_stale: false },
                Outcome::Resolved,
                Active,
                None,
            ),
            (
                Resolution::Confirmed { was_stale: true },
                Outcome::Resolved,
                Stale,
                None,
            ),
            (
                diverged(Unresolved, false),
                Outcome::Unresolved,
                Active,
                Some(Unresolved),
            ),
            (
                diverged(HsChanged, false),
                Outcome::Resolved,
                Active,
                Some(HsChanged),
            ),
            (diverged(Unresolved, true), Outcome::Unresolved, Stale, None),
            (diverged(HsChanged, true), Outcome::Resolved, Stale, None),
            (
                Resolution::NoRecord { was_stale: false },
                Outcome::Unresolved,
                Active,
                None,
            ),
            (
                Resolution::NoRecord { was_stale: true },
                Outcome::Unresolved,
                Stale,
                None,
            ),
            (
                Resolution::IgnoredOlder {
                    was_stale: false,
                    names_homeserver: true,
                },
                Outcome::Resolved,
                Active,
                None,
            ),
            (
                Resolution::IgnoredOlder {
                    was_stale: true,
                    names_homeserver: false,
                },
                Outcome::Unresolved,
                Stale,
                None,
            ),
            (
                Resolution::LookupFailed { mapping: Active },
                Outcome::Error,
                Active,
                None,
            ),
            (
                Resolution::LookupFailed { mapping: Unbound },
                Outcome::Error,
                Unbound,
                None,
            ),
        ];

        for (resolution, outcome, mapping, newly_stale) in cases {
            assert_eq!(resolution.outcome(), outcome, "{resolution:?}");
            assert_eq!(resolution.mapping(), mapping, "{resolution:?}");
            assert_eq!(resolution.newly_stale(), newly_stale, "{resolution:?}");
        }
    }

    /// Only an ignored older record counts for `ignored_older_record`, not the
    /// other resolutions that change nothing.
    #[test]
    fn test_only_an_ignored_older_record_counts_as_ignored() {
        let ignored = Resolution::IgnoredOlder {
            was_stale: false,
            names_homeserver: true,
        };
        assert!(ignored.ignored_older());

        let others = [
            Resolution::Unbound,
            Resolution::NoRecord { was_stale: false },
            Resolution::LookupFailed {
                mapping: MappingState::Active,
            },
        ];
        for other in others {
            assert!(!other.ignored_older(), "{other:?}");
        }
    }

    /// The exported label strings are part of the alerting contract; pin them.
    #[test]
    fn test_outcome_and_mapping_label_strings() {
        assert_eq!(Outcome::Resolved.as_str(), "resolved");
        assert_eq!(Outcome::Unresolved.as_str(), "unresolved");
        assert_eq!(Outcome::Error.as_str(), "error");

        let label = |mapping| mapping_attribute(mapping).value.to_string();
        assert_eq!(label(Some(MappingState::Unbound)), "unbound");
        assert_eq!(label(Some(MappingState::Active)), "active");
        assert_eq!(label(Some(MappingState::Stale)), "stale");
        assert_eq!(label(None), "unknown");
        assert_eq!(mapping_attribute(None).key.as_str(), "mapping");

        let reason = |reason: StaleReason| reason.attribute().value.to_string();
        assert_eq!(reason(StaleReason::Unresolved), "unresolved");
        assert_eq!(reason(StaleReason::HsChanged), "hs_changed");
        assert_eq!(StaleReason::HsChanged.attribute().key.as_str(), "reason");
    }

    #[test]
    fn test_bisection_order() {
        // Empty and single-element edge cases.
        assert!(bisection_order_user_pks(vec![]).is_empty());
        let lone = random_pk();
        let result = bisection_order_user_pks(vec![lone.clone()]);
        assert_eq!(result[0].as_bytes(), lone.as_bytes());

        // For 8 keys, verify the full BFS-bisection permutation.
        // Sort first to establish the ground-truth lexicographic order.
        let mut sorted: Vec<PublicKey> = (0..8).map(|_| random_pk()).collect();
        sorted.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));

        // BFS over a sorted array of 8 elements (half-open intervals) emits:
        //   (0,8)→4, (0,4)→2, (5,8)→6, (0,2)→1, (3,4)→3, (5,6)→5, (7,8)→7, (0,1)→0
        let expected_indices: [usize; 8] = [4, 2, 6, 1, 3, 5, 7, 0];

        let result = bisection_order_user_pks(sorted.clone());
        assert_eq!(result.len(), 8);
        for (pos, &idx) in expected_indices.iter().enumerate() {
            assert_eq!(
                result[pos].as_bytes(),
                sorted[idx].as_bytes(),
                "position {pos}: expected sorted[{idx}]"
            );
        }
    }
}
