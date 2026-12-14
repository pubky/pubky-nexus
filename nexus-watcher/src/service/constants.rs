use std::time::Duration;

/// Name of the watcher config file
pub const WATCHER_CONFIG_FILE_NAME: &str = "watcher-config.toml";
/// Written to [WATCHER_CONFIG_FILE_NAME] by [NexusWatcher::start_from_path](super::NexusWatcher::start_from_path)
/// when the file is missing
pub(crate) const DEFAULT_WATCHER_CONFIG_TOML: &str =
    include_str!("../../default.watcher-config.toml");
/// How long a processor run may take before it is logged as slow
// TODO(#1014): read it from the config file
pub const SLOW_RUN_THRESHOLD: Duration = Duration::from_secs(3_600);
