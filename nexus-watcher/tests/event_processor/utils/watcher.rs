use crate::event_processor::utils::default_moderation_tests;
use anyhow::{anyhow, Error, Result};
use base32::{encode, Alphabet};
use chrono::Utc;
use nexus_common::db::{PubkyConnector, RedisOps};
use nexus_common::models::file::FileDetails;
use nexus_common::models::homeserver::Homeserver;
use nexus_common::models::post::PostStream;
use nexus_common::models::traits::Collection;
use nexus_common::models::user::USER_SOCIAL_GRAPH_KEY_PARTS;
use nexus_common::utils::test_utils::default_ingestor_tests;
use nexus_common::WatcherConfig;
use nexus_common::{StackConfig, StackManager};
use nexus_watcher::errors::EventProcessorError;
use nexus_watcher::events::retry::event::RetryEvent;
use nexus_watcher::events::retry::{
    IndexKey, InitialBackoff, RedisRetryStore, RetryScheduler, RetryStore,
};
use nexus_watcher::events::{DefaultEventHandler, EventHandler};
use nexus_watcher::events::{Event, ParseResult};
use nexus_watcher::homeserver::{HomeserverClient, PubkyHomeserverClient};
use nexus_watcher::service::HsEventProcessorRunner;
use nexus_watcher::service::KeyBasedEventProcessorRunner;
use nexus_watcher::service::TEventProcessorRunner;
use pubky::ClientId;
use pubky::Keypair;
use pubky::PublicKey;
use pubky::ResourcePath;
use pubky_social_specs::legacy_v0::file_uri_builder;
use pubky_social_specs::legacy_v0::traits::HashId;
use pubky_social_specs::legacy_v0::{
    traits::{HasIdPath, HasPath, TimestampId},
    PubkyAppFile, PubkyAppFollow, PubkyAppPost, PubkyAppUser,
};
use pubky_social_specs::traits::{HasIdPath as _, HasPath as _, HashId as _};
use pubky_social_specs::{
    PubkyId, PubkySocialFollow, PubkySocialPost, PubkySocialTag, PubkySocialUser, Root,
};
use pubky_testnet::pubky_homeserver::ConfigToml;
use pubky_testnet::Testnet;
use std::net::SocketAddr;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tracing::debug;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Client ID the tests sign in with. Since pubky 0.10 a session is a grant issued to a client.
fn test_client_id() -> ClientId {
    ClientId::new("nexus-watcher.test").expect("static test client id is valid")
}

/// Generate a unique post ID for tests.
/// Uses PID-based offset for inter-process uniqueness and atomic counter
/// for intra-process uniqueness.
pub fn generate_post_id() -> String {
    let now = Utc::now().timestamp_micros() as u64;
    let pid_offset = (std::process::id() as u64) * 1000;
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);

    let timestamp = now + pid_offset + count;

    let bytes = timestamp.to_be_bytes();
    encode(Alphabet::Crockford, &bytes)
}

/// The config of the test homeserver: the testnet's default, with a short DHT request timeout.
///
/// While a testnet homeserver starts, its DHT client asks the testnet's first node for the
/// nodes near its own id and is told about itself, so it sends itself a request. It is a
/// client-only node and answers no request, and the start waits out the request timeout:
/// 2 seconds by default, in every test. The testnet's own nodes answer a lookup within a
/// millisecond and a store within about 20, so 100 ms leaves them room. At 10 ms the
/// homeserver's publish of its own record times out and it does not start.
fn test_homeserver_config() -> ConfigToml {
    let mut config = ConfigToml::default_test_config();
    config.pkdns.dht_request_timeout_ms = NonZeroU64::new(100);
    config
}

/// Struct to hold the setup environment for tests
pub struct WatcherTest {
    pub testnet: Testnet,
    /// The homeserver ID
    pub homeserver_id: PubkyId,
    /// The homeserver's admin server, which serves the WebDAV used by [`Self::put_as_admin`]
    pub admin_socket: SocketAddr,
    /// The event processor runner
    pub event_processor_runner: HsEventProcessorRunner,
    /// Whether to ensure event processing is complete
    pub ensure_event_processing: bool,
    /// Keeps the static files temp dir alive for the test.
    pub temp_dir: TempDir,
}

impl WatcherTest {
    /// Creates a test event processor runner with predefined configuration.
    ///
    /// This function sets up an `EventProcessorRunner` specifically for testing environments
    /// with hardcoded values that are appropriate for test scenarios.
    ///
    /// # Configuration Details
    /// - **Limit**: Set to 1000 events for test performance
    /// - **Files Path**: Uses test directory path for file operations
    /// - **Tracer Name**: Uses "watcher.test" for test-specific logging
    /// - **Moderation**: Configured with hardcoded moderator key and test tags
    ///
    /// # Moderation Setup
    /// Uses a hardcoded moderator public key and test moderation tags ("label_to_moderate")
    /// that are designed specifically for test scenarios and should not be used in production.
    ///
    /// # Returns
    /// Returns a fully configured `HsEventProcessorRunner` ready for use in tests.
    fn create_test_event_processor_runner(
        primary_homeserver: PubkyId,
        files_path: PathBuf,
        max_file_size: u64,
    ) -> HsEventProcessorRunner {
        let pubky = PubkyConnector::get().expect("PubkyConnector is initialised by setup");
        // Through `from_config`, as the watcher builds it, so the blob cap it reads is the one
        // the oversized-file tests set.
        let config = WatcherConfig {
            max_file_size,
            ..WatcherConfig::default()
        };
        let client: Arc<dyn HomeserverClient> =
            Arc::new(PubkyHomeserverClient::from_config(pubky, &config));
        // One retry queue: the scheduler enqueues to it and the handler's gate reads it
        let store: Arc<dyn RetryStore> = Arc::new(RedisRetryStore::new());
        let event_handler: Arc<dyn EventHandler> = Arc::new(DefaultEventHandler::new(
            default_moderation_tests(),
            default_ingestor_tests(),
            client.clone(),
            files_path,
            store.clone(),
        ));

        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

        let retry_scheduler = Arc::new(RetryScheduler::new(
            store,
            InitialBackoff {
                missing_dep_ms: 60_000,
                transient_ms: 10_000,
            },
        ));

        HsEventProcessorRunner {
            limit: 1000,
            event_handler,
            client,
            shutdown_rx,
            primary_homeserver,
            retry_scheduler,
        }
    }

    /// Sets up the test environment for the watcher.
    ///
    /// This function performs the following steps:
    /// 1. Reads configuration from environment variables.
    /// 2. Initializes database connectors for Neo4j and Redis.
    /// 3. Sets up the global DHT test network for the watcher (ephemeral testnet).
    /// 4. Creates and starts a test homeserver instance with a random public key.
    /// 5. Initializes the PubkyConnector with the test homeserver client.
    /// 6. Creates and configures the event processor with the test homeserver URL.
    ///
    /// # Returns
    /// Returns an instance of `Self` containing the configuration, homeserver,
    /// event processor, and other test setup details, including the shutdown receiver.
    pub async fn setup(max_file_size: Option<u64>) -> Result<Self> {
        if let Err(e) = StackManager::setup(&StackConfig::default()).await {
            return Err(Error::msg(format!("could not initialise the stack, {e:?}")));
        }

        let temp_dir = TempDir::new()?;
        let files_path = temp_dir.path().to_path_buf();

        // WARNING: testnet initialization is time expensive, we only init one per process
        // TODO: Maybe we should create a single testnet network (singleton and push there more homeservers)
        let mut testnet = Testnet::new_unseeded().await?;
        testnet.create_http_relay().await?;

        // Create a random homeserver with a random public key
        let homeserver = testnet
            .create_homeserver_with(test_homeserver_config(), Keypair::random())
            .await?;
        let homeserver_id = PubkyId::from(homeserver.public_key());
        let admin_socket = homeserver
            .admin_server()
            .map(|admin| admin.listen_socket())
            .ok_or_else(|| anyhow!("the test homeserver runs no admin server"))?;
        Homeserver::persist_if_unknown(homeserver_id.clone())
            .await
            .unwrap();

        // Initialize the PubkyConnector with the test homeserver client
        let sdk = testnet.sdk().unwrap();
        match PubkyConnector::init_from(sdk).await {
            Ok(_) => debug!("WatcherTest: PubkyConnector initialised"),
            Err(e) => panic!("WatcherTest: PubkyConnector initialization failed: {}", e),
        }

        let max_file_size = max_file_size.unwrap_or(nexus_common::DEFAULT_MAX_FILE_SIZE);

        // Initialize the test-scoped EventProcessorRunner; mirrors the standard processor behavior
        let event_processor_runner = Self::create_test_event_processor_runner(
            homeserver_id.clone(),
            files_path,
            max_file_size,
        );

        Ok(Self {
            testnet,
            homeserver_id,
            admin_socket,
            event_processor_runner,
            ensure_event_processing: true,
            temp_dir,
        })
    }

    /// Disables event processing and returns the modified instance.
    pub async fn remove_event_processing(mut self) -> Self {
        self.ensure_event_processing = false;
        self
    }

    /// Ensures that event processing is completed if it is enabled.
    pub async fn ensure_event_processing_complete(&mut self) -> Result<()> {
        if self.ensure_event_processing {
            self.event_processor_runner
                .build(self.homeserver_id.as_ref())
                .await
                .map_err(|e| anyhow!(e))?
                .run()
                .await
                .map_err(|e| anyhow!(e))?;
        }
        Ok(())
    }

    /// Reads the events of the users bound to `homeserver_id`, an external homeserver,
    /// the way the watcher does: through a key-based processor sharing the primary
    /// processor's client, handler and retry scheduler.
    pub async fn process_external_homeserver(&self, homeserver_id: &PubkyId) -> Result<()> {
        let runner = KeyBasedEventProcessorRunner::new(
            &WatcherConfig::default(),
            self.event_processor_runner.client.clone(),
            self.event_processor_runner.event_handler.clone(),
            self.event_processor_runner.retry_scheduler.clone(),
            self.event_processor_runner.shutdown_rx.clone(),
        );
        runner
            .build(homeserver_id.as_ref())
            .await
            .map_err(|e| anyhow!(e))?
            .run()
            .await
            .map_err(|e| anyhow!(e))?;
        Ok(())
    }

    /// Sends a PUT request to the homeserver with the provided object of data.
    ///
    /// This function performs the following steps:
    /// 1. Retrieves the Pubky client from the PubkyConnector.
    /// 2. Sends the object data to the specified homeserver URI using a PUT request.
    /// 3. Ensures that all event processing is complete after the PUT operation.
    ///
    /// # Parameters
    /// - `hs_path`: The homeserver path to the file to write the data to.
    /// - `object`: A generic type representing the data to be sent, which must implement `serde::Serialize`.
    pub async fn put<T>(
        &mut self,
        user_keypair: &Keypair,
        hs_path: &ResourcePath,
        object: T,
    ) -> Result<()>
    where
        T: serde::Serialize,
    {
        let pubky = PubkyConnector::get()?;

        let signer = pubky.signer(user_keypair.clone());
        let session = signer.signin(test_client_id()).await?;
        session
            .storage()
            .put(hs_path, serde_json::to_string(&object)?)
            .await?;
        self.ensure_event_processing_complete().await?;
        Ok(())
    }

    /// Writes `object` to `hs_path` of `user_id` through the homeserver's admin WebDAV, then
    /// processes the events like [`Self::put`]. Since pubky 0.10 a user cannot write a path that
    /// collides with a file or folder; the admin can, to repair data written before that rule.
    pub async fn put_as_admin<T>(
        &mut self,
        user_id: &str,
        hs_path: &ResourcePath,
        object: T,
    ) -> Result<()>
    where
        T: serde::Serialize,
    {
        // The admin password of the testnet homeserver's default test config
        reqwest::Client::new()
            .put(format!(
                "http://{}/dav/{user_id}{hs_path}",
                self.admin_socket
            ))
            .basic_auth("admin", Some("admin"))
            .body(serde_json::to_string(&object)?)
            .send()
            .await?
            .error_for_status()?;
        self.ensure_event_processing_complete().await?;
        Ok(())
    }

    /// Sends a DELETE request to the homeserver to remove content.
    ///
    /// This function performs the following steps:
    /// 1. Retrieves the Pubky client from the PubkyConnector.
    /// 2. Sends a DELETE request to the specified homeserver URI.
    /// 3. Ensures that all event processing is complete after the DELETE operation.
    ///
    /// # Parameters
    /// - `hs_path`: The homeserver path to the file to be deleted.
    ///
    pub async fn del(&mut self, user_keypair: &Keypair, hs_path: &ResourcePath) -> Result<()> {
        delete_object(user_keypair, hs_path).await?;
        self.ensure_event_processing_complete().await?;
        Ok(())
    }

    /// Deletes `hs_path` on the homeserver, runs no event processing, and hands the DEL line of
    /// the path to the event handler: for a test that handles its event lines itself. The
    /// object goes first, as it did before the homeserver wrote the event: a DEL of a path that
    /// still holds an object is not applied.
    ///
    /// The outer error is the homeserver's, the inner result the handler's.
    pub async fn del_and_handle(
        &self,
        user_keypair: &Keypair,
        hs_path: &ResourcePath,
    ) -> Result<Result<(), EventProcessorError>> {
        delete_object(user_keypair, hs_path).await?;
        let owner_id = user_keypair.public_key().to_z32();
        Ok(retrieve_and_handle_event_line(
            &format!("DEL pubky://{owner_id}{hs_path}"),
            &self.homeserver_id,
            self.event_processor_runner.event_handler.clone(),
        )
        .await)
    }

    /// Deletes `hs_path` of `user_id` through the homeserver's admin WebDAV and runs no event
    /// processing: for a user whose record names another homeserver by now, where a session
    /// of theirs would send the delete.
    pub async fn del_as_admin(&self, user_id: &str, hs_path: &ResourcePath) -> Result<()> {
        // The admin password of the testnet homeserver's default test config
        reqwest::Client::new()
            .delete(format!(
                "http://{}/dav/{user_id}{hs_path}",
                self.admin_socket
            ))
            .basic_auth("admin", Some("admin"))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    pub async fn register_user(&self, user_kp: &Keypair) -> Result<()> {
        let pubky = PubkyConnector::get()?;

        let signer = pubky.signer(user_kp.clone());
        let hs_pk = self
            .homeserver_id
            .to_public_key()
            .expect("the test homeserver id is a real public key");
        signer.signup(&hs_pk, None).await?;

        Ok(())
    }

    pub async fn register_user_in_hs(&self, user_kp: &Keypair, hs_pk: &PublicKey) -> Result<()> {
        let pubky = PubkyConnector::get()?;

        let signer = pubky.signer(user_kp.clone());
        signer.signup(hs_pk, None).await?;

        Ok(())
    }

    pub async fn create_user(&mut self, user_kp: &Keypair, user: &PubkyAppUser) -> Result<String> {
        let user_id = user_kp.public_key().to_z32();
        // Register the key in the homeserver
        self.register_user(user_kp).await?;

        // Write the user profile in the pubky.app repository
        let user_path = PubkyAppUser::hs_path();
        self.put(user_kp, &user_path, &user).await?;

        // Ranked, as most authors are, so the user's posts reach the sorted sets
        // every viewer shares. posts/trust_filter.rs unranks the authors it hides.
        rank_user(&user_id).await?;

        Ok(user_id)
    }

    /// If we attempt two consecutive sign-ups with the same key, the homeserver returns the following error:
    /// 412 Precondition Failed - Compare and swap failed; there is a more recent SignedPacket than the one seen before publishing.
    /// To prevent this error after the first sign-up, we will create/update the existing record instead of creating a new one
    pub async fn create_profile(
        &mut self,
        user_kp: &Keypair,
        user: &PubkyAppUser,
    ) -> Result<String> {
        let user_id = user_kp.public_key().to_z32();

        // Write the user profile in the pubky.app repository
        let user_path = PubkyAppUser::hs_path();
        self.put(user_kp, &user_path, &user).await?;

        Ok(user_id.to_string())
    }

    /// Creates a post with a unique ID generated from the current timestamp.
    /// Uses atomic counter and PID offset for uniqueness across parallel test runs.
    pub async fn create_post(
        &mut self,
        user_kp: &Keypair,
        post: &PubkyAppPost,
    ) -> Result<(String, ResourcePath)> {
        let post_id = generate_post_id();
        let post_path: ResourcePath = PubkyAppPost::create_path(&post_id).parse()?;
        // Write the post in the pubky.app repository
        self.put(user_kp, &post_path, post).await?;

        Ok((post_id, post_path))
    }

    /// Writes `user` as the `social/v1` profile, at `/pub/social/v1/profile.json`.
    pub async fn put_v1_profile(
        &mut self,
        user_kp: &Keypair,
        user: &PubkySocialUser,
    ) -> Result<ResourcePath> {
        let profile_path: ResourcePath = PubkySocialUser::create_path().parse()?;
        self.put(user_kp, &profile_path, user).await?;
        Ok(profile_path)
    }

    /// Writes `post` as the `social/v1` version `edit_id` of post `post_id`, at
    /// `/pub/social/v1/posts/{post_id}/{edit_id}.json`. A post is created with `edit_id ==
    /// post_id`; an edit takes a later id, such as one from [`generate_post_id`].
    pub async fn put_v1_post_version(
        &mut self,
        user_kp: &Keypair,
        post_id: &str,
        edit_id: &str,
        post: &PubkySocialPost,
    ) -> Result<ResourcePath> {
        let version_path: ResourcePath =
            PubkySocialPost::create_path_in(Root::Pub, post_id, edit_id, None).parse()?;
        self.put(user_kp, &version_path, post).await?;
        Ok(version_path)
    }

    /// Writes a `social/v1` follow of `followee_id`, at
    /// `/pub/social/v1/follows/{followee_id}.json`.
    pub async fn put_v1_follow(
        &mut self,
        follower_kp: &Keypair,
        followee_id: &str,
    ) -> Result<ResourcePath> {
        let follow_path: ResourcePath = PubkySocialFollow::create_path(followee_id).parse()?;
        self.put(follower_kp, &follow_path, PubkySocialFollow::new())
            .await?;
        Ok(follow_path)
    }

    /// Writes `tag` as a `social/v1` tag, at `/pub/social/v1/tags/{tag_id}.json`.
    pub async fn put_v1_tag(
        &mut self,
        tagger_kp: &Keypair,
        tag: &PubkySocialTag,
    ) -> Result<ResourcePath> {
        let tag_path: ResourcePath = PubkySocialTag::create_path(&tag.create_id()).parse()?;
        self.put(tagger_kp, &tag_path, tag).await?;
        Ok(tag_path)
    }

    pub async fn cleanup_user(&mut self, user_kp: &Keypair) -> Result<()> {
        let user_path = PubkyAppUser::hs_path();
        self.del(user_kp, &user_path).await
    }

    pub async fn cleanup_post(
        &mut self,
        user_kp: &Keypair,
        post_path: &ResourcePath,
    ) -> Result<()> {
        self.del(user_kp, post_path).await
    }

    pub async fn create_file(
        &mut self,
        user_kp: &Keypair,
        file: &PubkyAppFile,
    ) -> Result<(String, ResourcePath)> {
        let file_id = file.create_id();
        let file_path: ResourcePath = PubkyAppFile::create_path(&file_id).parse()?;
        self.put(user_kp, &file_path, file).await?;

        Ok((file_id, file_path))
    }

    pub async fn create_file_from_body(
        &mut self,
        user_kp: &Keypair,
        homeserver_uri: &str,
        object: Vec<u8>,
    ) -> Result<()> {
        let pubky = PubkyConnector::get()?;

        let signer = pubky.signer(user_kp.clone());
        let session = signer.signin(test_client_id()).await?;
        session.storage().put(homeserver_uri, object).await?;
        Ok(())
    }

    pub async fn cleanup_file(
        &mut self,
        user_kp: &Keypair,
        file_path: &ResourcePath,
    ) -> Result<()> {
        self.del(user_kp, file_path).await
    }

    pub async fn create_follow(
        &mut self,
        follower_kp: &Keypair,
        followee_id: &str,
    ) -> Result<ResourcePath> {
        let follow_relationship = PubkyAppFollow {
            created_at: Utc::now().timestamp_millis(),
        };
        let follow_path = follow_relationship.hs_path(followee_id);
        self.put(follower_kp, &follow_path, follow_relationship)
            .await?;
        Ok(follow_path)
    }
}

/// Deletes the object at `hs_path` of `user_keypair`'s storage on the homeserver their record
/// names.
async fn delete_object(user_keypair: &Keypair, hs_path: &ResourcePath) -> Result<()> {
    let pubky = PubkyConnector::get()?;

    let signer = pubky.signer(user_keypair.clone());
    let session = signer.signin(test_client_id()).await?;
    session.storage().delete(hs_path).await?;
    Ok(())
}

/// Retrieves an event from the homeserver and handles it asynchronously.
/// # Arguments
/// * `event_line` - A string slice that represents the URI of the event to be retrieved
///   from the homeserver. It contains the event type and the homeserver uri
/// * `homeserver_id` - The homeserver the event is handled as read from
///
/// # Errors
/// Throws an error if event parsing fails
pub async fn retrieve_and_handle_event_line(
    event_line: &str,
    homeserver_id: &PubkyId,
    event_handler: Arc<dyn EventHandler>,
) -> Result<(), EventProcessorError> {
    match Event::parse_event(event_line)? {
        ParseResult::Parsed(event) => event_handler.handle(&event, homeserver_id).await,
        ParseResult::Skipped(_) | ParseResult::UnrecognizedUri { .. } => Ok(()),
    }
}

/// NOTE: This might not be needed anymore because the `RetryManager` runs in the same thread as the watcher
/// Previously, we were spawning the `RetryManager` in a separate task
///
/// Attempts to read an event index with retries before timing out
/// # Arguments
/// * `event_index` - The index key to check
pub async fn assert_eventually_exists(event_index: &IndexKey) {
    const SLEEP_MS: u64 = 3;
    const MAX_RETRIES: usize = 50;

    for attempt in 0..MAX_RETRIES {
        debug!(
            "RetryEvent: Trying to read index {:?}, attempt {}/{} ({}ms)",
            event_index,
            attempt + 1,
            MAX_RETRIES,
            SLEEP_MS * attempt as u64
        );
        match RetryEvent::check_index_key(event_index).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => panic!("Error while getting index: {e:?}"),
        };
        // Nap time
        tokio::time::sleep(Duration::from_millis(SLEEP_MS)).await;
    }
    panic!("TIMEOUT: It takes to much time to read the RetryManager new index")
}

/// Common assertions for FileDetails of an existing file
pub async fn assert_file_details(
    user_id: &str,
    file_id: &str,
    blob_absolute_url: &str,
    file: &PubkyAppFile,
) -> FileDetails {
    let file_absolute_url = file_uri_builder(user_id.into(), file_id.into());

    let files = FileDetails::get_by_ids(vec![vec![user_id, file_id].as_slice()].as_slice())
        .await
        .expect("Failed to fetch files from Nexus");

    let result_file = files[0].as_ref().expect("Created file was not found.");

    assert_eq!(result_file.id, file_id);
    assert_eq!(result_file.src, blob_absolute_url);
    assert_eq!(result_file.uri, file_absolute_url);
    assert_eq!(result_file.size, file.size as i64);
    assert_eq!(result_file.name, file.name);
    assert_eq!(result_file.owner_id, user_id);

    result_file.clone()
}

pub trait HomeserverIdPath: HasIdPath {
    fn hs_path(pubky_id: &str) -> ResourcePath {
        Self::create_path(pubky_id).parse().unwrap()
    }
}
impl<T> HomeserverIdPath for T where T: HasIdPath {}

pub trait HomeserverPath: HasPath {
    fn hs_path() -> ResourcePath {
        Self::create_path().parse().unwrap()
    }
}
impl<T> HomeserverPath for T where T: HasPath {}

pub trait HomeserverHashIdPath: HashId + HasIdPath {
    fn hs_path(&self) -> ResourcePath {
        let id = self.create_id();
        Self::create_path(&id).parse().unwrap()
    }
}
impl<T> HomeserverHashIdPath for T where T: HashId + HasIdPath {}

pub trait HomeserverPathForPubkyId {
    fn hs_path(&self, pubky_id: &str) -> ResourcePath;
}
impl HomeserverPathForPubkyId for PubkyAppFollow {
    fn hs_path(&self, pubky_id: &str) -> ResourcePath {
        Self::create_path(pubky_id).parse().unwrap()
    }
}

/// Puts `user_id` in the trust ranking, below every fixture user, so the
/// fixture's positions are untouched.
pub async fn rank_user(user_id: &str) -> Result<()> {
    PostStream::put_index_sorted_set(&USER_SOCIAL_GRAPH_KEY_PARTS, &[(1e9, user_id)], None, None)
        .await?;
    Ok(())
}

/// Takes `user_id` out of the trust ranking: their posts no longer reach the
/// sorted sets every viewer shares.
pub async fn unrank_user(user_id: &str) -> Result<()> {
    PostStream::remove_from_index_sorted_set(None, &USER_SOCIAL_GRAPH_KEY_PARTS, &[user_id])
        .await?;
    Ok(())
}
