use nexus_common::models::user::{PkdnsHomeserverResolver, UserIngestor};
mod classify;
mod epoch_metrics;
pub mod event;
mod gate;
pub mod inputs;
mod route;
pub mod target;
mod translation;

pub use classify::SkipReason;
pub use event::{Event, ParseResult};
pub use target::EventTarget;

use crate::errors::{EventProcessorError, HsRequestError};
use crate::METER_NAME;
use nexus_common::models::takedown::is_taken_down;
use nexus_common::WatcherConfig;
use opentelemetry::{global, metrics::Counter};
use pubky::{PubkyResource, PublicKey};
use pubky_social_specs::PubkyId;
use pubky_watcher::{EventType, ResourceReader};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};
use tracing::debug;

/// Parses `uri` into the [`PubkyResource`] the client reads. Every way the SDK can refuse a
/// URI is a validation of the request (a missing `<user>/<path>`, an invalid key, an empty
/// or `..` path segment), which fails the event as a request failure, retried, carrying the
/// SDK's reason.
pub(crate) fn parse_resource(uri: &str) -> Result<PubkyResource, EventProcessorError> {
    uri.parse().map_err(|error| {
        let message = match error {
            pubky::Error::Request(pubky::errors::RequestError::Validation { message }) => message,
            other => other.to_string(),
        };
        HsRequestError::RequestFailed { message }.into()
    })
}

/// Counter for events skipped because the moderator took their record down.
static TAKEN_DOWN: LazyLock<Counter<u64>> = LazyLock::new(|| {
    global::meter(METER_NAME)
        .u64_counter("watcher.events.taken_down")
        .with_description("Events skipped because the moderator took their record down")
        .build()
});

pub mod handlers;
mod moderation;
pub mod retry;
pub mod v0_to_v1;

use gate::Gate;
pub(crate) use gate::{confirm_flip, is_flip};
use handlers::utils::bounded;
use inputs::{ReferenceTarget, ResourceKey, TagInput};
pub use moderation::Moderation;
use retry::{RedisRetryStore, RetryStore};
use route::resolve_reference;
use translation::{
    translate_del, translate_put, translate_put_from_path, TranslatedDel, TranslatedPut,
};

/// The Handler every Run and the Retry processor share: `pubky-watcher`'s [`EventHandler`]
/// over Nexus's [`Event`] and [`EventProcessorError`].
///
/// [`EventHandler`]: pubky_watcher::EventHandler
pub type Handler = dyn pubky_watcher::EventHandler<Event, EventProcessorError>;

/// Nexus's [`Handler`]: gives each Event its meaning in the graph and Redis.
pub struct DefaultEventHandler {
    moderation: Arc<Moderation>,
    ingestor: Arc<UserIngestor>,
    client: Arc<dyn ResourceReader>,

    /// Local files directory on Nexus used for file-backed events.
    files_path: PathBuf,

    /// The retry queue the gate reads a `v0` user's queued flip from, before a `pubky.app`
    /// DEL or a `social/v1` write of theirs is decided. The same queue the runners enqueue to and the retry
    /// processor drains: [`RedisRetryStore`] in production, an in-memory one in tests.
    retry_store: Arc<dyn RetryStore>,
}

impl DefaultEventHandler {
    pub fn new(
        moderation: Arc<Moderation>,
        ingestor: Arc<UserIngestor>,
        client: Arc<dyn ResourceReader>,
        files_path: PathBuf,
        retry_store: Arc<dyn RetryStore>,
    ) -> Self {
        Self {
            moderation,
            ingestor,
            client,
            files_path,
            retry_store,
        }
    }

    /// Builds a handler that fetches through `client`, deriving its moderation rules
    /// and user ingestor from config, and reading the Redis retry queue. The ingestor
    /// resolves users' homeservers through `resolver`.
    pub fn from_config(
        config: &WatcherConfig,
        client: Arc<dyn ResourceReader>,
        resolver: Arc<dyn PkdnsHomeserverResolver>,
    ) -> Self {
        let ingestor = UserIngestor::from_config(&config.stack, resolver);
        Self::new(
            Moderation::from_config(config),
            Arc::new(ingestor),
            client,
            config.stack.files_path.clone(),
            Arc::new(RedisRetryStore::new()),
        )
    }
}

#[async_trait::async_trait]
impl pubky_watcher::EventHandler<Event, EventProcessorError> for DefaultEventHandler {
    async fn handle(
        &self,
        event: &Event,
        hs_pubkey: &PublicKey,
    ) -> Result<(), EventProcessorError> {
        // Before any fetch. An ignored event stores no event line, and `Ok` moves the cursor
        // on and removes its retry entry. A deferred event, a `v0` user's `pubky.app` DEL or
        // `social/v1` write, waits on the flip as a tag waits on its post: queued with the
        // dependency class and held while the flip's entry is in the queue; after the flip
        // the user is at `v1`, the gate ignores the DEL and handles the write. A flip dropped
        // or dead-lettered on retry frees them: the DELs then run against `v0` and the writes
        // are ignored.
        let gate = match gate::check(event, self.retry_store.as_ref()).await? {
            Gate::Ignore => return Ok(()),
            Gate::Defer => {
                return Err(EventProcessorError::MissingDependency {
                    dependency: vec![gate::flip_profile_uri(event.target.user_id())],
                })
            }
            gate @ (Gate::Handle | Gate::Flip) => gate,
        };

        if gate == Gate::Flip {
            // The flip step first, before any fetch, so the user's move does not wait for the
            // homeserver. A failure inside it is a `FlipFailed` that leaves the user at `v0` and
            // is queued without limit while they are. The flip logs the failed step and one
            // summary line. Once the step lands, the event is a `v1` user's profile PUT and
            // takes the ordinary path below, retry limit included.
            handlers::user::flip(event.target.user_id(), self.files_path.as_path()).await?;
        }

        match event.event_type {
            EventType::Put => {
                handle_put_event(
                    event,
                    self.files_path.as_path(),
                    self.moderation.clone(),
                    self.ingestor.clone(),
                    self.client.as_ref(),
                    hs_pubkey,
                )
                .await
            }
            EventType::Del => {
                match handle_del_event(event, self.files_path.as_path(), self.ingestor.clone())
                    .await
                {
                    // Any version DEL removes the logical v1 post. A DEL of a post already gone
                    // (another version's DEL, or a retry after the graph delete) or never
                    // indexed has nothing to retract or delete: acknowledged, and, as for a
                    // pubky.app post, its line is not stored.
                    Err(EventProcessorError::SkipIndexing) if is_social_post(&event.target) => {
                        return Ok(())
                    }
                    result => result,
                }
            }
        }?;

        let hs_id = PubkyId::from(hs_pubkey.clone());
        event.to_event_line(&hs_id).store().await?;
        Ok(())
    }
}

/// Handles a PUT event: translates its resource and dispatches it to the matching handler.
///
/// A resource with a body is fetched through `client` from `hs_pubkey`, the homeserver whose
/// stream delivered the event, capped for a JSON object, and translated from its bytes. A
/// resource with none, a `social/v1` file, is translated from its path alone and its handler
/// downloads the bytes under the file cap, so the JSON fetch is skipped.
pub async fn handle_put_event(
    event: &Event,
    files_path: &Path,
    moderation: Arc<Moderation>,
    ingestor: Arc<UserIngestor>,
    client: &dyn ResourceReader,
    hs_pubkey: &PublicKey,
) -> Result<(), EventProcessorError> {
    // Whatever order events arrive in, a record the moderator took down stays down. A
    // copy left behind by an earlier attempt whose removal failed is removed here too.
    if remove_if_taken_down(&event.uri, files_path, &ingestor).await? {
        TAKEN_DOWN.add(1, &[]);
        debug!(event.uri = %event.uri, "Record was taken down by the moderator; skipping event");
        return Ok(());
    }

    let translated = match translate_put_from_path(&event.target) {
        Some(translated) => translated,
        None => {
            let pubky_resource = parse_resource(&event.uri)?;
            let blob = client.read_resource(hs_pubkey, &pubky_resource).await?;
            translate_put(&event.uri, &event.target, &blob)?
        }
    };

    let outcome = match translated {
        TranslatedPut::User { user_id, user } => handlers::user::sync_put(user, user_id).await,
        TranslatedPut::Post { key, post } => handlers::post::sync_put(post, key, &ingestor).await,
        TranslatedPut::Follow {
            user_id,
            followee_id,
        } => handlers::follow::sync_put(user_id, followee_id, &ingestor).await,
        TranslatedPut::Bookmark { key, bookmark } => {
            handlers::bookmark::sync_put(bookmark, key).await
        }
        TranslatedPut::Tag { key, tag } => {
            // A moderator tag takes the takedown path, whatever it tags.
            if moderation.should_delete(&tag.label, &key.owner_id) {
                moderation
                    .apply_moderation(&tag.label, tag.tagged, &event.uri, files_path, &ingestor)
                    .await
            } else {
                put_tag(tag, key, &ingestor).await
            }
        }
        TranslatedPut::File { key, file } => {
            handlers::file::sync_put(file, key, files_path, &ingestor, client, hs_pubkey).await
        }
        TranslatedPut::V1File { key, hash } => {
            handlers::file::sync_put_v1(key, &hash, files_path, &ingestor, client, hs_pubkey).await
        }
    };
    outcome?;

    // Checked again once written: see `remove_if_taken_down`.
    remove_if_taken_down(&event.uri, files_path, &ingestor).await?;
    Ok(())
}

/// Indexes a non-moderator tag by what it tags, so the same tag gives the same result from either
/// folder (`pubky.app/tags` or `social/v1/tags`; another app's folder is skipped before this):
///
/// - a post or a user: a post or user tag ([`handlers::tag::sync_put`]);
/// - a foreign resource or a file, at either epoch's address: a `Resource` tag
///   ([`handlers::tag::sync_put_resource`]);
/// - a tag or anything else: [`EventProcessorError::UnsupportedTarget`], never retried. A
///   `social/vN` target dropped here comes back through a reindex once Nexus speaks that epoch.
pub async fn put_tag(
    tag: TagInput,
    key: ResourceKey,
    ingestor: &UserIngestor,
) -> Result<(), EventProcessorError> {
    match &tag.tagged.target {
        ReferenceTarget::Post(_) | ReferenceTarget::User(_) => {
            handlers::tag::sync_put(tag, key, ingestor).await
        }
        ReferenceTarget::Foreign | ReferenceTarget::File(_) => {
            handlers::tag::sync_put_resource(tag, key).await
        }
        target @ (ReferenceTarget::Tag { .. } | ReferenceTarget::Other) => {
            Err(EventProcessorError::UnsupportedTarget(format!(
                "The tagged resource {} is neither a post, a user, a file nor a foreign resource, instead is: {}",
                bounded(&tag.tagged.uri),
                bounded(&format!("{target:?}"))
            )))
        }
    }
}

/// Removes the record at `uri` if the moderator took it down, and returns whether it did.
///
/// Run before a record is fetched and again once it is written. The moderator's tag may
/// have been read by another loop (primary, external, retry) while the record was being
/// fetched, and found nothing to delete yet: if the takedown is recorded by the second
/// check, the record is removed there; if later, the moderator's own delete runs after
/// the write and removes it. A removal that failed is finished on the event's retry, by
/// the first check. Removing what is already gone does nothing.
///
/// The record is looked up by its [`route::takedown_key`], the key its takedown was recorded
/// under. An address no parser reads is looked up as written; none is ever recorded.
pub async fn remove_if_taken_down(
    uri: &str,
    files_path: &Path,
    ingestor: &UserIngestor,
) -> Result<bool, EventProcessorError> {
    let key = route::takedown_key(uri).unwrap_or_else(|_| uri.to_string());
    if !is_taken_down(&key).await? {
        return Ok(false);
    }
    let target = resolve_reference(uri).target;
    // Boxed: the delete handlers' futures would otherwise nest inside every PUT's.
    match Box::pin(Moderation::remove_taken_down(
        target, uri, files_path, ingestor,
    ))
    .await
    {
        Ok(()) | Err(EventProcessorError::SkipIndexing) => Ok(true),
        Err(e) => Err(e),
    }
}

/// Whether `target` is a `social/v1` post version file.
fn is_social_post(target: &target::EventTarget) -> bool {
    matches!(target, target::EventTarget::Social(_))
        && matches!(translate_del(target), Ok(TranslatedDel::Post(_)))
}

/// Handles a DEL event: translate, dispatch to the matching handler. A file DEL of either epoch
/// reaches the one file handler, which picks the folder by the id.
pub async fn handle_del_event(
    event: &Event,
    files_path: &Path,
    ingestor: Arc<UserIngestor>,
) -> Result<(), EventProcessorError> {
    match translate_del(&event.target)? {
        TranslatedDel::User { user_id } => handlers::user::del(user_id).await,
        TranslatedDel::Post(key) => handlers::post::del(key, &ingestor).await,
        TranslatedDel::Follow {
            user_id,
            followee_id,
        } => handlers::follow::del(user_id, followee_id).await,
        TranslatedDel::Tag(key) => handlers::tag::del_at(key, &event.uri).await,
        TranslatedDel::Bookmark(key) => handlers::bookmark::del(key).await,
        TranslatedDel::File(key) => handlers::file::del(key, files_path).await,
    }
}

#[cfg(test)]
mod tests {
    use super::parse_resource;
    use crate::errors::{EventProcessorError, HsRequestError};
    use crate::events::retry::RetryScheduler;

    /// A resource URI the SDK cannot parse fails as a request that is retried, carrying the
    /// SDK's reason, as it did when Nexus converted every SDK error itself.
    #[test]
    fn a_malformed_resource_uri_is_a_retried_request_failure() {
        let error = parse_resource("pubky://no-path-here").unwrap_err();

        assert!(
            matches!(
                &error,
                EventProcessorError::HsRequest(HsRequestError::RequestFailed { message })
                    if message == "missing `<user>/<path>`"
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "PubkyClientError: Request failed: missing `<user>/<path>`"
        );
        assert!(RetryScheduler::should_enqueue_related_event(&error));
        assert!(!error.should_not_retry_now());
    }

    #[test]
    fn a_well_formed_resource_uri_parses() {
        let user = "1hb71xx9km3f4pw5izsy1gn19ff1uuuqonw4mcygzobwkryujoiy";
        let resource =
            parse_resource(&format!("pubky://{user}/pub/pubky.app/posts/0033SSE3B1FQ0")).unwrap();
        assert_eq!(resource.owner.z32(), user);
        assert_eq!(resource.path.as_str(), "/pub/pubky.app/posts/0033SSE3B1FQ0");
    }
}
