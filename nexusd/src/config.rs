use async_trait::async_trait;
use nexus_common::{file::ConfigLoader, types::DynError};
use nexus_common::{
    ApiConfig, FeaturesConfig, JobConfig, StackConfig, TrustRankConfig, WatcherConfig,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::{fmt::Debug, path::PathBuf};
use tracing::error;

/// The sole configuration file name recognized by nexusd
pub const CONFIG_FILE_NAME: &str = "config.toml";
const DEFAULT_CONFIG_TOML: &str = include_str!("../default.config.toml");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfig {
    /// `[api]`, without the shared `[stack]`: read it through [Self::api_config]
    #[serde(default)]
    api: ApiConfig,
    /// `[watcher]`, without the shared `[stack]`: read it through [Self::watcher_config]
    #[serde(default)]
    watcher: WatcherConfig,
    pub stack: StackConfig,
    /// Scheduling config per cron job, keyed by job name (`[jobs.<name>]`).
    #[serde(default)]
    pub jobs: HashMap<String, JobConfig>,
    /// Trust-rank computation parameters (`[trust_rank]`).
    #[serde(default)]
    pub trust_rank: TrustRankConfig,
    /// App feature switches (`[features]`).
    #[serde(default)]
    pub features: FeaturesConfig,
}

impl DaemonConfig {
    /// Given a directory path, writes the default [DaemonConfig] file into it if absent,
    /// then parses and returns the loaded config
    pub async fn read_or_create_config_file(
        expanded_path: PathBuf,
    ) -> Result<DaemonConfig, DynError> {
        let config_file_path = expanded_path.join(CONFIG_FILE_NAME);

        println!("nexusd loading config file {}", config_file_path.display());
        Self::load_or_create(&config_file_path, DEFAULT_CONFIG_TOML)
            .await
            .inspect_err(|e| {
                error!("Failed to load config file: {e}");
            })
    }

    /// Returns the `[api]` settings with the shared `[stack]`
    pub fn api_config(&self) -> ApiConfig {
        ApiConfig {
            stack: self.stack.clone(),
            ..self.api.clone()
        }
    }

    /// Returns the `[watcher]` settings with the shared `[stack]`
    pub fn watcher_config(&self) -> WatcherConfig {
        WatcherConfig {
            stack: self.stack.clone(),
            features: self.features.clone(),
            ..self.watcher.clone()
        }
    }
}

#[async_trait]
impl ConfigLoader<DaemonConfig> for DaemonConfig {}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, net::SocketAddr, path::PathBuf, str::FromStr, time::Duration};

    use nexus_common::file::{validate_and_expand_path, ConfigLoader};
    use nexus_common::{
        config::watcher::{DEFAULT_MAX_FILE_SIZE, DEFAULT_MODERATION_ID},
        default_trust_report_dir, Level, DEFAULT_TRUST_ALPHA, DEFAULT_TRUST_MAX_ITERATIONS,
        DEFAULT_TRUST_REPORT_LIMIT, DEFAULT_TRUST_TOLERANCE,
    };
    use pubky_social_specs::PubkyId;

    use super::{DaemonConfig, DEFAULT_CONFIG_TOML};

    /// [DEFAULT_CONFIG_TOML] with the `seed = []` line of `[section]` replaced by `line`.
    fn replace_seed_in(section: &str, line: &str) -> String {
        let header = format!("[{section}]\n");
        let (head, tail) = DEFAULT_CONFIG_TOML
            .split_once(&header)
            .expect("the default config has the section");
        assert!(
            tail.contains("seed = []\n"),
            "the section has an empty seed"
        );
        format!("{head}{header}{}", tail.replacen("seed = []\n", line, 1))
    }

    #[tokio_shared_rt::test(shared)]
    async fn test_toml_parsing() {
        let c: DaemonConfig = DaemonConfig::read_or_create_config_file(
            tempfile::TempDir::new().unwrap().path().to_path_buf(),
        )
        .await
        .unwrap();

        assert_eq!(c.api.public_addr, SocketAddr::from(([127, 0, 0, 1], 8080)));

        assert!(!c.stack.net.testnet);
        assert_eq!(c.stack.net.testnet_host, "localhost");
        assert_eq!(c.watcher.key_based_events_limit, 50);
        assert_eq!(c.watcher.user_poll_interval_ms, 5_000);
        assert_eq!(c.watcher.user_idle_poll_interval_ms, 300_000);
        assert_eq!(c.watcher.user_tasks_sync_interval_ms, 10_000);
        assert_eq!(c.watcher.max_user_tasks, None);
        assert_eq!(c.watcher.hs_resolver_interval_ms, 10_000);
        assert_eq!(c.watcher.retry_processor_interval_ms, 10_000);
        assert_eq!(c.watcher.max_file_size, DEFAULT_MAX_FILE_SIZE);
        assert_eq!(
            c.watcher.moderation_id,
            PubkyId::try_from(DEFAULT_MODERATION_ID).unwrap()
        );
        assert_eq!(
            c.watcher.moderated_tags,
            vec![
                "hatespeech",
                "harassement",
                "terrorism",
                "violence",
                "illegal_activities",
                "il_adult_nu_sex_act",
            ]
        );
        assert!(c.stack.net.external_hs_pk_blacklist.is_empty());
        assert_eq!(c.stack.net.pubky_http_request_timeout_secs, 300);
        assert_eq!(
            c.stack.net.pubky_client_http_request_timeout(),
            Duration::from_secs(300)
        );

        assert_eq!(c.stack.log_level, Level::Info);
        assert_eq!(
            c.stack.files_path,
            validate_and_expand_path(PathBuf::from_str("~/.pubky-nexus/static/files").unwrap())
                .unwrap()
        );
        assert_eq!(c.stack.otlp.name, "nexusd");
        assert!(c.stack.otlp.endpoint.is_none());
        assert!(c.stack.otlp.resource_attributes.is_empty());
        assert_eq!(c.stack.db.redis, "redis://127.0.0.1:6379");
        assert_eq!(c.stack.db.neo4j.uri, "bolt://localhost:7687");

        // Influencer job is opt-in
        assert!(
            !c.jobs.keys().any(|k| k.starts_with("influencers-cache")),
            "influencer cache jobs must be opt-in; found {:#?}",
            c.jobs
        );
        // Hot-tags job is opt-in
        assert!(
            !c.jobs.keys().any(|k| k.starts_with("hot-tags-cache")),
            "hot-tags cache jobs must be opt-in; found {:#?}",
            c.jobs
        );
        // The most-followed job runs on its own schedule, so the config leaves it out
        assert!(
            !c.jobs.contains_key("most-followed-cache"),
            "the most-followed job must keep its own schedule; found {:#?}",
            c.jobs
        );
        let trust_job = c
            .jobs
            .get("trust-recompute")
            .expect("[jobs.trust-recompute] should be present");
        assert!(trust_job.cron.is_none());
        assert!(!c.features.hide_unranked_authors);
        assert!(c.watcher_config().seed.is_empty());
        assert!(c.trust_rank.seed.is_empty());
        assert_eq!(c.trust_rank.alpha, DEFAULT_TRUST_ALPHA);
        assert_eq!(c.trust_rank.max_iterations, DEFAULT_TRUST_MAX_ITERATIONS);
        assert_eq!(c.trust_rank.tolerance, DEFAULT_TRUST_TOLERANCE);
        assert!(!c.trust_rank.report_enabled);
        assert_eq!(c.trust_rank.report_dir, default_trust_report_dir());
        assert_eq!(c.trust_rank.report_limit, DEFAULT_TRUST_REPORT_LIMIT);
    }

    /// `[api]` and `[watcher]` carry no stack of their own, so the service
    /// configs must take the shared `[stack]`.
    #[test]
    fn test_service_configs_take_the_shared_stack() {
        let toml = DEFAULT_CONFIG_TOML.replace(r#"log_level = "info""#, r#"log_level = "debug""#);

        let c =
            DaemonConfig::try_from_str(&toml).expect("config with a debug log level should parse");

        assert_eq!(c.stack.log_level, Level::Debug);
        assert_eq!(c.api_config().stack, c.stack);
        assert_eq!(c.watcher_config().stack, c.stack);
    }

    /// A `[jobs.<name>]` section parses into a keyed [`JobConfig`], with its cron
    /// stored verbatim.
    #[test]
    fn test_job_config_parsing() {
        let toml = format!("{DEFAULT_CONFIG_TOML}\n[jobs.example]\ncron = \"0 0 3 * * *\"\n");

        let c = DaemonConfig::try_from_str(&toml).expect("config with a job section should parse");

        assert_eq!(c.jobs["example"].cron.as_deref(), Some("0 0 3 * * *"));
    }

    /// An absent cron leaves the job unscheduled (the default).
    #[test]
    fn test_job_config_defaults_to_no_cron() {
        let toml = format!("{DEFAULT_CONFIG_TOML}\n[jobs.example]\n");

        let c = DaemonConfig::try_from_str(&toml)
            .expect("config with an empty job section should parse");

        assert!(c.jobs["example"].cron.is_none());
    }

    /// A valid `[jobs.trust-recompute] cron` expression parses and is stored verbatim.
    #[test]
    fn test_trust_job_cron_parsing() {
        let toml =
            DEFAULT_CONFIG_TOML.replace(r#"#cron = "0 0 3 * * *""#, r#"cron = "0 0 3 * * *""#);

        let c = DaemonConfig::try_from_str(&toml).expect("config with a valid cron should parse");

        assert_eq!(
            c.jobs["trust-recompute"].cron.as_deref(),
            Some("0 0 3 * * *")
        );
    }

    /// Uncommenting the per-timeframe influencer cache sections yields three
    /// distinct jobs, each with its own cron.
    #[test]
    fn test_influencer_job_crons_parse_verbatim() {
        let toml = format!(
            "{DEFAULT_CONFIG_TOML}\n\
             [jobs.influencers-cache-today]\n\
             cron = \"0 7,37 * * * *\"\n\
             [jobs.influencers-cache-this-week]\n\
             cron = \"0 17 */3 * * *\"\n\
             [jobs.influencers-cache-this-month]\n\
             cron = \"0 27 3,15 * * *\"\n"
        );

        let c = DaemonConfig::try_from_str(&toml)
            .expect("config with per-timeframe influencer crons should parse");

        assert_eq!(
            c.jobs["influencers-cache-today"].cron.as_deref(),
            Some("0 7,37 * * * *")
        );
        assert_eq!(
            c.jobs["influencers-cache-this-week"].cron.as_deref(),
            Some("0 17 */3 * * *")
        );
        assert_eq!(
            c.jobs["influencers-cache-this-month"].cron.as_deref(),
            Some("0 27 3,15 * * *")
        );
    }

    /// Uncommenting the per-timeframe hot-tags cache sections yields four
    /// distinct jobs, each with its own cron.
    #[test]
    fn test_hot_tags_job_crons_parse_verbatim() {
        let toml = format!(
            "{DEFAULT_CONFIG_TOML}\n\
             [jobs.hot-tags-cache-today]\n\
             cron = \"0 12,42 * * * *\"\n\
             [jobs.hot-tags-cache-this-week]\n\
             cron = \"0 22 */3 * * *\"\n\
             [jobs.hot-tags-cache-this-month]\n\
             cron = \"0 32 3,15 * * *\"\n\
             [jobs.hot-tags-cache-all-time]\n\
             cron = \"0 47 3,15 * * *\"\n"
        );

        let c = DaemonConfig::try_from_str(&toml)
            .expect("config with per-timeframe hot-tags crons should parse");

        assert_eq!(
            c.jobs["hot-tags-cache-today"].cron.as_deref(),
            Some("0 12,42 * * * *")
        );
        assert_eq!(
            c.jobs["hot-tags-cache-this-week"].cron.as_deref(),
            Some("0 22 */3 * * *")
        );
        assert_eq!(
            c.jobs["hot-tags-cache-this-month"].cron.as_deref(),
            Some("0 32 3,15 * * *")
        );
        assert_eq!(
            c.jobs["hot-tags-cache-all-time"].cron.as_deref(),
            Some("0 47 3,15 * * *")
        );
    }

    /// The trust filter switch parses and reaches the watcher's config, a
    /// config that predates it keeps the filter off, and a misspelled switch
    /// fails to parse instead of being ignored.
    #[test]
    fn test_hide_unranked_authors_parsing() {
        let on = DEFAULT_CONFIG_TOML.replace(
            "hide_unranked_authors = false",
            "hide_unranked_authors = true",
        );
        let c = DaemonConfig::try_from_str(&on).expect("switch on should parse");
        assert!(c.features.hide_unranked_authors);
        assert!(c.watcher_config().features.hide_unranked_authors);

        let absent = DEFAULT_CONFIG_TOML
            .replace("[features]\n", "")
            .replace("hide_unranked_authors = false\n", "");
        assert!(!absent.contains("[features]"));
        let c =
            DaemonConfig::try_from_str(&absent).expect("a config without [features] should parse");
        assert!(!c.features.hide_unranked_authors);

        let typo = DEFAULT_CONFIG_TOML.replace("hide_unranked_authors", "hide_unranked_author");
        assert!(DaemonConfig::try_from_str(&typo).is_err());
    }

    /// `trust_rank.report_enabled` and `trust_rank.report_dir` parse, with `~` expanded.
    #[test]
    fn test_trust_report_config_parsing() {
        let toml = DEFAULT_CONFIG_TOML
            .replace("report_enabled = false", "report_enabled = true")
            .replace(
                r#"report_dir = "~/.pubky-nexus/trust-reports""#,
                r#"report_dir = "~/custom/reports""#,
            );

        let c = DaemonConfig::try_from_str(&toml)
            .expect("config with trust reports enabled should parse");

        assert!(c.trust_rank.report_enabled);
        assert_eq!(
            c.trust_rank.report_dir,
            validate_and_expand_path(PathBuf::from_str("~/custom/reports").unwrap()).unwrap()
        );
    }

    /// A populated `trust_rank.seed` list parses into `PubkyId` entries, in order.
    #[test]
    fn test_trust_seed_parsing() {
        let hs1 = "8um71us3fyw6h8wbcxb5ar3rwusy1a6u49956ikzojg3gcwd1dty";
        let hs2 = "operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo";

        let toml = replace_seed_in("trust_rank", &format!("seed = [\"{hs1}\", \"{hs2}\"]\n"));

        let c = DaemonConfig::try_from_str(&toml).expect("config with a trust seed should parse");

        assert_eq!(
            c.trust_rank.seed,
            vec![
                PubkyId::try_from(hs1).unwrap(),
                PubkyId::try_from(hs2).unwrap(),
            ]
        );
    }

    /// Duplicate `trust_rank.seed` ids are silently deduplicated, preserving
    /// first-occurrence order.
    #[test]
    fn test_trust_seed_dedupes_duplicates() {
        let hs1 = "8um71us3fyw6h8wbcxb5ar3rwusy1a6u49956ikzojg3gcwd1dty";
        let hs2 = "operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo";

        let toml = replace_seed_in(
            "trust_rank",
            &format!("seed = [\"{hs1}\", \"{hs2}\", \"{hs1}\"]\n"),
        );

        let c =
            DaemonConfig::try_from_str(&toml).expect("config with duplicated seeds should parse");

        assert_eq!(
            c.trust_rank.seed,
            vec![
                PubkyId::try_from(hs1).unwrap(),
                PubkyId::try_from(hs2).unwrap(),
            ],
            "duplicate seed ids should be removed, keeping first-occurrence order"
        );
    }

    /// `trust_rank.alpha` must be in `(0, 1]`; out-of-range values fail config parsing.
    #[test]
    fn test_trust_alpha_rejects_out_of_range() {
        for bad_alpha in ["0.0", "1.5", "-0.1"] {
            let toml = DEFAULT_CONFIG_TOML.replace("alpha = 0.35", &format!("alpha = {bad_alpha}"));
            assert!(
                DaemonConfig::try_from_str(&toml).is_err(),
                "alpha = {bad_alpha} should be rejected"
            );
        }
    }

    /// An unknown key under `[trust_rank]` (e.g. a typo'd `report_enable`) must
    /// fail config parsing rather than parse silently into no effect.
    #[test]
    fn test_trust_rank_rejects_unknown_key() {
        let toml = format!("{DEFAULT_CONFIG_TOML}\nreport_enable = true\n");
        assert!(
            DaemonConfig::try_from_str(&toml).is_err(),
            "an unknown [trust_rank] key must be rejected"
        );
    }

    /// `trust_rank.max_iterations` must be at least 1; zero fails config parsing.
    #[test]
    fn test_trust_max_iterations_rejects_zero() {
        let toml = DEFAULT_CONFIG_TOML.replace("max_iterations = 200", "max_iterations = 0");
        assert!(
            DaemonConfig::try_from_str(&toml).is_err(),
            "max_iterations = 0 should be rejected"
        );
    }

    /// `report_limit` must be ≥ 1; zero fails parsing.
    #[test]
    fn test_trust_report_limit_rejects_zero() {
        let toml = DEFAULT_CONFIG_TOML.replace("report_limit = 10000", "report_limit = 0");
        assert!(
            DaemonConfig::try_from_str(&toml).is_err(),
            "report_limit = 0 should be rejected"
        );
    }

    /// `trust_rank.tolerance` must be finite and non-negative; bad values fail config parsing.
    #[test]
    fn test_trust_tolerance_rejects_invalid() {
        for bad_tolerance in ["-0.1", "nan", "inf"] {
            let toml = DEFAULT_CONFIG_TOML.replace(
                "tolerance = 0.0000001",
                &format!("tolerance = {bad_tolerance}"),
            );
            assert!(
                DaemonConfig::try_from_str(&toml).is_err(),
                "tolerance = {bad_tolerance} should be rejected"
            );
        }
    }

    /// Optional `[stack.otlp.resource_attributes]` parses into a string map.
    #[test]
    fn test_otlp_resource_attributes_parsing() {
        let toml = format!(
            "{DEFAULT_CONFIG_TOML}\n\
             [stack.otlp.resource_attributes]\n\
             host = \"nexus-1\"\n\
             env = \"prod\"\n\
             region = \"eu-central\"\n\
             \"deployment.environment\" = \"production\"\n\
             \"service.instance.id\" = \"nexusd-01\"\n"
        );

        let c = DaemonConfig::try_from_str(&toml)
            .expect("config with otlp resource_attributes should parse");

        let expected = HashMap::from([
            ("host".to_string(), "nexus-1".to_string()),
            ("env".to_string(), "prod".to_string()),
            ("region".to_string(), "eu-central".to_string()),
            (
                "deployment.environment".to_string(),
                "production".to_string(),
            ),
            ("service.instance.id".to_string(), "nexusd-01".to_string()),
        ]);
        assert_eq!(c.stack.otlp.resource_attributes, expected);
    }

    /// A populated `external_hs_pk_blacklist` is parsed into the expected
    /// `Vec<PubkyId>`, preserving the order and number of entries.
    #[test]
    fn test_external_hs_pk_blacklist_parsing() {
        let hs1 = "8um71us3fyw6h8wbcxb5ar3rwusy1a6u49956ikzojg3gcwd1dty";
        let hs2 = "operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo";

        let toml = DEFAULT_CONFIG_TOML.replace(
            "external_hs_pk_blacklist = []",
            &format!(r#"external_hs_pk_blacklist = ["{hs1}", "{hs2}"]"#),
        );

        let c = DaemonConfig::try_from_str(&toml)
            .expect("config with a populated blacklist should parse");

        assert_eq!(
            c.stack.net.external_hs_pk_blacklist,
            vec![
                PubkyId::try_from(hs1).unwrap(),
                PubkyId::try_from(hs2).unwrap(),
            ],
            "blacklist entries should parse, in order, into PubkyId values"
        );
    }

    /// An invalid public key in the blacklist must fail config parsing, since
    /// `PubkyId` validates the z32 encoding on deserialization.
    #[test]
    fn test_external_hs_pk_blacklist_rejects_invalid_pk() {
        let toml = DEFAULT_CONFIG_TOML.replace(
            "external_hs_pk_blacklist = []",
            r#"external_hs_pk_blacklist = ["not-a-valid-pubky"]"#,
        );

        assert!(
            DaemonConfig::try_from_str(&toml).is_err(),
            "an invalid public key in the blacklist must fail config parsing"
        );
    }

    #[test]
    fn test_pubky_http_request_timeout_secs_rejects_zero() {
        let toml = DEFAULT_CONFIG_TOML.replace(
            "pubky_http_request_timeout_secs = 300",
            "pubky_http_request_timeout_secs = 0",
        );

        assert!(
            DaemonConfig::try_from_str(&toml).is_err(),
            "pubky_http_request_timeout_secs must be at least 1 second"
        );
    }

    #[test]
    fn test_pubky_http_request_timeout_secs_defaults_when_omitted() {
        let toml = DEFAULT_CONFIG_TOML.replace("pubky_http_request_timeout_secs = 300\n", "");

        let config = DaemonConfig::try_from_str(&toml)
            .expect("config without pubky_http_request_timeout_secs should use the default");

        assert_eq!(config.stack.net.pubky_http_request_timeout_secs, 300);
    }

    /// A config written for an older build still loads: the legacy `hs_resolver_sleep`
    /// field name (renamed to `hs_resolver_interval_ms` to clarify it is a scheduling
    /// interval, not a post-run sleep) parses via its serde alias, the removed
    /// batch-feed fields are ignored, even with a value they used to reject, and a
    /// missing `[watcher] seed` is an empty list.
    #[test]
    fn test_legacy_hs_resolver_interval_alias_still_parses() {
        let toml = replace_seed_in("watcher", "")
            .replace(
                "hs_resolver_interval_ms = 10000",
                "hs_resolver_sleep = 20000",
            )
            .replace(
                "[watcher]\n",
                "[watcher]\n\
                 homeserver = \"8um71us3fyw6h8wbcxb5ar3rwusy1a6u49956ikzojg3gcwd1dty\"\n\
                 events_limit = 5000\n\
                 primary_hs_monitoring_interval_ms = 5000\n\
                 watcher_sleep = 7000\n",
            );

        let c = DaemonConfig::try_from_str(&toml)
            .expect("legacy hs_resolver_sleep and the removed batch-feed fields must still parse");

        assert_eq!(c.watcher.hs_resolver_interval_ms, 20_000);
        assert!(c.watcher_config().seed.is_empty());
    }

    /// A config file written before each user had a task keeps loading: the keys that were
    /// removed are ignored, and the keys that were added take their defaults.
    #[test]
    fn test_config_from_before_user_tasks_still_loads() {
        let toml = DEFAULT_CONFIG_TOML
            .replace(
                "user_poll_interval_ms = 5000",
                "external_hs_monitoring_interval_ms = 5000",
            )
            .replace(
                "user_idle_poll_interval_ms = 300000",
                "monitored_homeservers_limit = 50",
            )
            .replace("user_tasks_sync_interval_ms = 10000", "");
        for removed in [
            "external_hs_monitoring_interval_ms = 5000",
            "monitored_homeservers_limit = 50",
        ] {
            assert!(toml.contains(removed), "{removed} is not in the config");
        }
        assert!(!toml.contains("_interval_ms = 300000"));
        assert!(!toml.contains("user_tasks_sync_interval_ms = "));

        let c = DaemonConfig::try_from_str(&toml).expect("an older config file must still load");

        assert_eq!(c.watcher.user_poll_interval_ms, 5_000);
        assert_eq!(c.watcher.user_idle_poll_interval_ms, 300_000);
        assert_eq!(c.watcher.user_tasks_sync_interval_ms, 10_000);
    }

    /// The shipped config reads every user: the limit is a commented line until an operator
    /// sets it, and `0` is a limit like any other.
    #[test]
    fn test_max_user_tasks_is_read_when_set() {
        for (line, expected) in [
            ("max_user_tasks = 5000", Some(5_000)),
            ("max_user_tasks = 0", Some(0)),
        ] {
            let toml = DEFAULT_CONFIG_TOML.replace("# max_user_tasks = 5000", line);
            assert!(toml.contains(&format!("\n{line}\n")), "{line} is not set");

            let c = DaemonConfig::try_from_str(&toml).expect("the config loads");

            assert_eq!(c.watcher_config().max_user_tasks, expected);
        }
    }

    #[test]
    fn test_periodic_watcher_intervals_reject_zero() {
        let zero_intervals = [
            ("user_poll_interval_ms = 5000", "user_poll_interval_ms = 0"),
            (
                "user_idle_poll_interval_ms = 300000",
                "user_idle_poll_interval_ms = 0",
            ),
            (
                "user_tasks_sync_interval_ms = 10000",
                "user_tasks_sync_interval_ms = 0",
            ),
            (
                "hs_resolver_interval_ms = 10000",
                "hs_resolver_interval_ms = 0",
            ),
            (
                "retry_processor_interval_ms = 10000",
                "retry_processor_interval_ms = 0",
            ),
        ];

        for (configured_value, zero_value) in zero_intervals {
            let toml = DEFAULT_CONFIG_TOML.replace(configured_value, zero_value);
            assert!(
                DaemonConfig::try_from_str(&toml).is_err(),
                "{zero_value} must be rejected"
            );
        }
    }
}
