# Nexus Watcher

Nexus Watcher is a service that monitors events from Pubky homeservers and updates the Nexus databases accordingly.  
For each user it indexes, it reads the user's events from the `/events-stream` endpoint of their homeserver, starting from that user's own cursor, and processes them ensuring that the graph database (Neo4j) and Redis indexes remain synchronized.

## Features

- **Event Processing:**  
  Processes various types of events such as posts, bookmarks, follows, tags, and user profile updates using the [`pubky-social-specs`](https://github.com/pubky/pubky-social-specs) object builder.

- **Retry Mechanism:**  
  Supports retry logic for events that fail to index due to missing dependencies or other transient errors

- **Integration with Nexus Common:**  
  Leverages shared components from the `nexus-common` crate for configuration, database access, logging, and stack management

- **Configurable and Extensible:**  
  Provides a builder API to configure service parameters such as database settings, logging level, files path, and more.

- **Comprehensive Testing:**  
  Comes with an extensive test suite covering all event types and error conditions

## Quick Examples

The main entry point is available via the builder in the `nexus_watcher::service` module. For example, you can start the watcher using:

```rust
use nexus_watcher::service::NexusWatcher;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    NexusWatcher::builder().run().await
}
```

Alternatively, if you prefer to load the configuration from a file:

```rust
use nexus_watcher::service::NexusWatcher;
use std::path::PathBuf;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    NexusWatcher::start_from_path(PathBuf::from("path/to/config/folder")).await?;
    Ok(())
}
```

## License

This project is licensed under the MIT License.
