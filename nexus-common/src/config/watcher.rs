use super::file::ConfigLoader;
use super::{default_stack, FeaturesConfig, StackConfig};
use async_trait::async_trait;
use pubky_social_specs::legacy_v0::VALIDATION_LIMITS;
use pubky_social_specs::PubkyId;
use serde::{de::Error, Deserialize, Deserializer, Serialize};
use std::fmt::Debug;

/// Default for [WatcherConfig::key_based_events_limit]
pub const DEFAULT_KEY_BASED_EVENTS_LIMIT: u16 = 50;
/// Default for [WatcherConfig::user_poll_interval_ms]
pub const DEFAULT_USER_POLL_INTERVAL_MS: u64 = 5_000;
/// Default for [WatcherConfig::user_idle_poll_interval_ms]
pub const DEFAULT_USER_IDLE_POLL_INTERVAL_MS: u64 = 300_000;
/// Default for [WatcherConfig::user_tasks_sync_interval_ms]
pub const DEFAULT_USER_TASKS_SYNC_INTERVAL_MS: u64 = 10_000;
/// Default for [WatcherConfig::hs_resolver_interval_ms]
pub const DEFAULT_HS_RESOLVER_INTERVAL_MS: u64 = 10_000;
/// Default for [WatcherConfig::hs_resolver_ttl]: 1 hour in milliseconds
pub const DEFAULT_HS_RESOLVER_TTL: u64 = 3_600_000;
/// Default for [WatcherConfig::retry_processor_interval_ms]
pub const DEFAULT_RETRY_PROCESSOR_INTERVAL_MS: u64 = 10_000;
/// Default for [WatcherConfig::initial_backoff_secs]
pub const DEFAULT_INITIAL_BACKOFF_SECS: u64 = 60;
/// Default for [WatcherConfig::max_backoff_secs]
pub const DEFAULT_MAX_BACKOFF_SECS: u64 = 3_600;

/// Extra-safety check: Upper bound for [WatcherConfig::key_based_events_limit]
pub const MAX_KEY_BASED_EVENTS_LIMIT: u16 = 100;
/// Default for [WatcherConfig::max_file_size] — the v0 blob size cap from `pubky-social-specs`
pub const DEFAULT_MAX_FILE_SIZE: u64 = VALIDATION_LIMITS.max_blob_size_bytes as u64;

// Retry configuration defaults
/// Default for [EventRetryConfig::max_retries]
pub const DEFAULT_MAX_RETRIES: u32 = 10;
/// Default for [EventRetryConfig::max_dependency_retries]
pub const DEFAULT_MAX_DEPENDENCY_RETRIES: u32 = 50;
/// Default for [EventRetryConfig::initial_backoff_secs] (transient errors)
pub const DEFAULT_INITIAL_TRANSIENT_BACKOFF_SECS: u64 = 10;
/// Default for [EventRetryConfig::max_backoff_secs] (transient errors)
pub const DEFAULT_MAX_TRANSIENT_BACKOFF_SECS: u64 = 3_600;
/// Default for [EventRetryConfig::initial_missing_dep_backoff_secs]
pub const DEFAULT_INITIAL_MISSING_DEP_BACKOFF_SECS: u64 = 60;
/// Default for [EventRetryConfig::max_missing_dep_backoff_secs]
pub const DEFAULT_MAX_MISSING_DEP_BACKOFF_SECS: u64 = 3_600;

// Default moderation service key (test user key, overridden by config.toml value)
pub const DEFAULT_MODERATION_ID: &str = "uo7jgkykft4885n8cruizwy6khw71mnu5pq3ay9i8pw1ymcn85ko";
// Moderation service key
pub const MODERATED_TAGS: [&str; 6] = [
    "hatespeech",
    "harassement",
    "terrorism",
    "violence",
    "illegal_activities",
    "il_adult_nu_sex_act",
];

/// Event retry limits and backoff
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct EventRetryConfig {
    /// Transient error retry limit before dead-letter
    pub max_retries: u32,
    /// Safety net for homeservers that disappear silently (no DEL events, content just gone)
    pub max_dependency_retries: u32,
    /// Base for exponential backoff on transient retries (seconds)
    pub initial_backoff_secs: u64,
    /// Backoff ceiling for transient retries (seconds)
    pub max_backoff_secs: u64,
    /// Base for MissingDependency polling backoff (seconds)
    pub initial_missing_dep_backoff_secs: u64,
    /// Backoff ceiling for MissingDependency (seconds)
    pub max_missing_dep_backoff_secs: u64,
}

impl Default for EventRetryConfig {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MAX_RETRIES,
            max_dependency_retries: DEFAULT_MAX_DEPENDENCY_RETRIES,
            initial_backoff_secs: DEFAULT_INITIAL_TRANSIENT_BACKOFF_SECS,
            max_backoff_secs: DEFAULT_MAX_TRANSIENT_BACKOFF_SECS,
            initial_missing_dep_backoff_secs: DEFAULT_INITIAL_MISSING_DEP_BACKOFF_SECS,
            max_missing_dep_backoff_secs: DEFAULT_MAX_MISSING_DEP_BACKOFF_SECS,
        }
    }
}

/// Configuration settings for the Nexus Watcher service
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct WatcherConfig {
    /// Maximum events per read of a user, on every homeserver.
    /// Must not exceed [MAX_KEY_BASED_EVENTS_LIMIT].
    #[serde(
        default = "default_key_based_events_limit",
        deserialize_with = "deserialize_key_based_events_limit"
    )]
    pub key_based_events_limit: u16,

    /// Wait (ms) before a user is read again after a read that found events. A read that
    /// filled [`Self::key_based_events_limit`] is followed at once.
    #[serde(
        default = "default_user_poll_interval_ms",
        deserialize_with = "deserialize_nonzero_interval_ms"
    )]
    pub user_poll_interval_ms: u64,

    /// Longest wait (ms) between the reads of a user with no new events. The wait doubles
    /// from [`Self::user_poll_interval_ms`] with every read that finds none.
    #[serde(
        default = "default_user_idle_poll_interval_ms",
        deserialize_with = "deserialize_nonzero_interval_ms"
    )]
    pub user_idle_poll_interval_ms: u64,

    /// Scheduling interval (ms) at which the users' tasks are brought in line with the
    /// graph: started for users newly read, stopped for users no longer read.
    #[serde(
        default = "default_user_tasks_sync_interval_ms",
        deserialize_with = "deserialize_nonzero_interval_ms"
    )]
    pub user_tasks_sync_interval_ms: u64,

    /// Most users read, each by their own task. Unset, the default, every user is read.
    /// Set, the users read are the most trusted, then the ones on the homeservers hosting
    /// the most trust, then the ones indexed first; the others are not read until a task is
    /// free. `0` reads no user.
    #[serde(default)]
    pub max_user_tasks: Option<usize>,

    /// Scheduling interval (ms) at which the user HS resolver task is triggered.
    /// The alias `hs_resolver_sleep` is kept for backward compatibility.
    #[serde(
        default = "default_hs_resolver_interval_ms",
        alias = "hs_resolver_sleep",
        deserialize_with = "deserialize_nonzero_interval_ms"
    )]
    pub hs_resolver_interval_ms: u64,

    /// Minimum time (ms) before a user's homeserver mapping is re-resolved.
    /// Users whose `HOSTED_BY.resolved_at` is newer than this TTL are skipped.
    #[serde(default = "default_hs_resolver_ttl")]
    pub hs_resolver_ttl: u64,

    /// Initial backoff duration (in seconds) after a failed read of a user's events
    #[serde(default = "default_initial_backoff_secs")]
    pub initial_backoff_secs: u64,

    /// Maximum backoff duration (in seconds) for a user whose reads keep failing
    #[serde(default = "default_max_backoff_secs")]
    pub max_backoff_secs: u64,

    /// Scheduling interval (ms) at which the retry processor task is triggered.
    #[serde(
        default = "default_retry_processor_interval_ms",
        deserialize_with = "deserialize_nonzero_interval_ms"
    )]
    pub retry_processor_interval_ms: u64,

    /// Max file size in bytes (Content-Length check + streaming enforcement).
    /// Rejected files are permanent failures (not retried). Defaults to the v0 blob cap of `pubky-social-specs`.
    #[serde(default = "default_max_file_size")]
    pub max_file_size: u64,

    #[serde(default = "default_stack")]
    pub stack: StackConfig,

    #[serde(default)]
    pub features: FeaturesConfig,

    #[serde(default)]
    pub retry: EventRetryConfig,

    // Moderation
    pub moderation_id: PubkyId,
    pub moderated_tags: Vec<String>,

    /// Users to ingest at start, after [Self::moderation_id], in this order (not the trust-rank
    /// seed). A key not yet in the graph is looked up in PKARR at each start.
    #[serde(default)]
    pub seed: Vec<PubkyId>,
}

impl Default for WatcherConfig {
    /// The default values are derived from predefined constants
    /// This implementation is not secure as it may panic if the moderation
    /// identifier fails to parse, but it ensures a valid initial state
    fn default() -> Self {
        let moderation_id = PubkyId::try_from(DEFAULT_MODERATION_ID)
            .expect("Hardcoded default moderation should be a valid pubky id");
        Self {
            stack: StackConfig::default(),
            features: FeaturesConfig::default(),
            key_based_events_limit: DEFAULT_KEY_BASED_EVENTS_LIMIT,
            user_poll_interval_ms: DEFAULT_USER_POLL_INTERVAL_MS,
            user_idle_poll_interval_ms: DEFAULT_USER_IDLE_POLL_INTERVAL_MS,
            user_tasks_sync_interval_ms: DEFAULT_USER_TASKS_SYNC_INTERVAL_MS,
            max_user_tasks: None,
            hs_resolver_interval_ms: DEFAULT_HS_RESOLVER_INTERVAL_MS,
            hs_resolver_ttl: DEFAULT_HS_RESOLVER_TTL,
            initial_backoff_secs: DEFAULT_INITIAL_BACKOFF_SECS,
            max_backoff_secs: DEFAULT_MAX_BACKOFF_SECS,
            retry_processor_interval_ms: DEFAULT_RETRY_PROCESSOR_INTERVAL_MS,
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            retry: EventRetryConfig::default(),
            moderation_id,
            moderated_tags: MODERATED_TAGS.iter().map(|s| s.to_string()).collect(),
            seed: Vec::new(),
        }
    }
}

fn default_hs_resolver_interval_ms() -> u64 {
    DEFAULT_HS_RESOLVER_INTERVAL_MS
}

fn default_user_poll_interval_ms() -> u64 {
    DEFAULT_USER_POLL_INTERVAL_MS
}

fn default_user_idle_poll_interval_ms() -> u64 {
    DEFAULT_USER_IDLE_POLL_INTERVAL_MS
}

fn default_user_tasks_sync_interval_ms() -> u64 {
    DEFAULT_USER_TASKS_SYNC_INTERVAL_MS
}

fn default_key_based_events_limit() -> u16 {
    DEFAULT_KEY_BASED_EVENTS_LIMIT
}

fn deserialize_key_based_events_limit<'de, D: Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    check_limit(
        u16::deserialize(d)?,
        "key_based_events_limit",
        MAX_KEY_BASED_EVENTS_LIMIT,
    )
}

fn deserialize_nonzero_interval_ms<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    match u64::deserialize(d)? {
        0 => Err(D::Error::custom("scheduling interval cannot be 0ms")),
        value => Ok(value),
    }
}

fn check_limit<E: Error>(val: u16, field: &str, max: u16) -> Result<u16, E> {
    match val {
        0 => Err(E::custom(format!("{field} must be at least 1"))),
        v if v > max => Err(E::custom(format!("{field} ({v}) exceeds max ({max})"))),
        v => Ok(v),
    }
}

fn default_hs_resolver_ttl() -> u64 {
    DEFAULT_HS_RESOLVER_TTL
}

#[async_trait]
impl ConfigLoader<WatcherConfig> for WatcherConfig {}

fn default_initial_backoff_secs() -> u64 {
    DEFAULT_INITIAL_BACKOFF_SECS
}

fn default_max_backoff_secs() -> u64 {
    DEFAULT_MAX_BACKOFF_SECS
}

fn default_retry_processor_interval_ms() -> u64 {
    DEFAULT_RETRY_PROCESSOR_INTERVAL_MS
}

fn default_max_file_size() -> u64 {
    DEFAULT_MAX_FILE_SIZE
}
