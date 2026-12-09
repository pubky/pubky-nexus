use nexus_common::models::user::UserIngestor;
mod classify;
mod epoch_metrics;
pub mod event;
mod gate;
pub mod inputs;
mod route;
pub mod target;
mod translation;

pub use classify::SkipReason;
pub use event::{Event, EventType, ParseResult};
pub use target::EventTarget;

use crate::errors::EventProcessorError;
use crate::homeserver::HomeserverClient;
use crate::service::indexer::HsMapping;
use crate::METER_NAME;
use nexus_common::models::takedown::is_taken_down;
use nexus_common::WatcherConfig;
use opentelemetry::{global, metrics::Counter};
use pubky::PubkyResource;
use pubky_social_specs::PubkyId;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};
use tracing::{debug, info};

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
use retry::{RedisRetryStore, RetryScheduler, RetryStore};
use route::resolve_reference;
use translation::{
    translate_del, translate_put, translate_put_from_path, TranslatedDel, TranslatedPut,
};

/// Trait for handling events.
///
/// This trait abstracts event handling logic to allow for flexible implementations,
/// including mocked versions for testing.
#[async_trait::async_trait]
pub trait EventHandler: Send + Sync {
    /// Handles `event`, read from the homeserver `homeserver_id`, whose key the stored event
    /// line starts with.
    async fn handle(
        &self,
        event: &Event,
        homeserver_id: &PubkyId,
    ) -> Result<(), EventProcessorError>;

    /// Handles the DEL `event` at its retry limit, where [`Self::handle`] has not learnt what
    /// its path holds: the DEL is applied unasked. The default is for a handler that asks
    /// nothing.
    async fn handle_del_at_limit(
        &self,
        event: &Event,
        homeserver_id: &PubkyId,
    ) -> Result<(), EventProcessorError> {
        self.handle(event, homeserver_id).await
    }

    /// Whether `event`, queued for a retry after it was read from `origin_homeserver_id`,
    /// is still that homeserver's to deliver. An entry can wait an hour between attempts,
    /// and by then its user may be read on another homeserver. A handler that keeps no
    /// user-to-homeserver mapping retries every entry.
    async fn retries(
        &self,
        _event: &Event,
        _origin_homeserver_id: &PubkyId,
    ) -> Result<bool, EventProcessorError> {
        Ok(true)
    }
}

/// Whether a DEL asks its homeserver what the path holds before it is applied.
#[derive(Clone, Copy, PartialEq)]
enum DelRule {
    /// Asked: an object a PUT indexes is put, and the DEL is not applied.
    AskPath,
    /// Not asked, and the DEL is applied: at its retry limit the homeserver has not said, or
    /// the PUT of what is there has not gone through. A path left empty is far likelier than
    /// one written again, and what the user deleted would otherwise stay indexed for good.
    Apply,
}

/// Default implementation of `EventHandler` that uses the actual event handling logic.
pub struct DefaultEventHandler {
    moderation: Arc<Moderation>,
    ingestor: Arc<UserIngestor>,
    client: Arc<dyn HomeserverClient>,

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
        client: Arc<dyn HomeserverClient>,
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
    /// resolves users' homeservers through `client` too.
    pub fn from_config(config: &WatcherConfig, client: Arc<dyn HomeserverClient>) -> Self {
        let ingestor = UserIngestor::from_config(&config.stack, client.clone());
        Self::new(
            Moderation::from_config(config),
            Arc::new(ingestor),
            client,
            config.stack.files_path.clone(),
            Arc::new(RedisRetryStore::new()),
        )
    }

    /// Puts the object the path of the DEL `event` holds on `homeserver_id`, as the object's
    /// own PUT event does, and returns whether it did: the index then holds what the path
    /// holds, and the DEL tells of an older state of it.
    ///
    /// `false` when there is nothing a PUT indexes: the path is empty, or holds an object a PUT
    /// is refused for (an invalid one, or a post with other parents than the indexed post's,
    /// which is another post and not an edit of it). The DEL then stands, so a user's delete
    /// is never lost to what they wrote there since. A failure a PUT is tried again for fails
    /// the DEL the same way, until its retry limit ([`DelRule::Apply`]).
    async fn puts_held_object(
        &self,
        event: &Event,
        homeserver_id: &PubkyId,
    ) -> Result<bool, EventProcessorError> {
        // Asked first: a PUT that already has the object's bytes fetches nothing, and would
        // take an empty path for one that holds them.
        if !holds_object(event, self.client.as_ref(), homeserver_id).await? {
            return Ok(false);
        }
        let put = handle_put_event(
            event,
            self.files_path.as_path(),
            self.moderation.clone(),
            self.ingestor.clone(),
            self.client.as_ref(),
            homeserver_id,
        )
        .await;
        not_tried_again(put.map(|()| true))
    }
}

/// Whether the path of `event` holds an object on `homeserver_id` now. One over the resource
/// cap is an object: a file can be.
async fn holds_object(
    event: &Event,
    client: &dyn HomeserverClient,
    homeserver_id: &PubkyId,
) -> Result<bool, EventProcessorError> {
    let resource: PubkyResource = event.uri.parse()?;
    let fetched = client.get_resource(homeserver_id, &resource).await;
    match fetched.map_err(EventProcessorError::from) {
        Ok(_) | Err(EventProcessorError::FetchSizeExceeded(..)) => Ok(true),
        Err(error) => not_tried_again(Err(error)),
    }
}

/// `false` for a failure that is final: nothing to find, or nothing that will be indexed. A
/// failure an event is tried again for stays one.
fn not_tried_again(found: Result<bool, EventProcessorError>) -> Result<bool, EventProcessorError> {
    match found {
        Err(error) if !RetryScheduler::should_enqueue_related_event(&error) => Ok(false),
        found => found,
    }
}

impl DefaultEventHandler {
    /// Handles `event`, read from `homeserver_id`, a DEL by `del_rule`.
    async fn handle_by(
        &self,
        event: &Event,
        homeserver_id: &PubkyId,
        del_rule: DelRule,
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
                    homeserver_id,
                )
                .await
            }
            EventType::Del => {
                // The DEL tells of an older state of its path: a PUT after it wrote the
                // object that is there, and the index holds that now. Applying the DEL would
                // remove it, and the PUT, read again, would add it back as new, with its
                // notifications. Acknowledged, and its line is not stored.
                if del_rule == DelRule::AskPath
                    && self.puts_held_object(event, homeserver_id).await?
                {
                    debug!(event.uri = %event.uri, "The path holds an object again; skipping DEL");
                    return Ok(());
                }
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

        event.to_event_line(homeserver_id).store().await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl EventHandler for DefaultEventHandler {
    async fn handle(
        &self,
        event: &Event,
        homeserver_id: &PubkyId,
    ) -> Result<(), EventProcessorError> {
        self.handle_by(event, homeserver_id, DelRule::AskPath).await
    }

    async fn handle_del_at_limit(
        &self,
        event: &Event,
        homeserver_id: &PubkyId,
    ) -> Result<(), EventProcessorError> {
        self.handle_by(event, homeserver_id, DelRule::Apply).await
    }

    async fn retries(
        &self,
        event: &Event,
        origin_homeserver_id: &PubkyId,
    ) -> Result<bool, EventProcessorError> {
        let user_id = event.target.user_id();
        let mapping = HsMapping::stored(user_id, origin_homeserver_id).await?;
        let retries = HsMapping::retries_here(mapping.as_ref());
        if !retries {
            info!(
                %user_id, ?mapping, origin_homeserver = %origin_homeserver_id, event.uri = %event.uri,
                "User is mapped to another homeserver than the one this event was read from; not retrying it"
            );
        }
        Ok(retries)
    }
}

/// Handles a PUT event: translates its resource and dispatches it to the matching handler.
///
/// A resource with a body is fetched through `client` from `homeserver_id`, the homeserver whose
/// stream delivered the event, capped for a JSON object, and translated from its bytes. A
/// resource with none, a `social/v1` file, is translated from its path alone and its handler
/// downloads the bytes under the file cap, so the JSON fetch is skipped.
pub async fn handle_put_event(
    event: &Event,
    files_path: &Path,
    moderation: Arc<Moderation>,
    ingestor: Arc<UserIngestor>,
    client: &dyn HomeserverClient,
    homeserver_id: &PubkyId,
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
            let pubky_resource: PubkyResource = event.uri.parse()?;
            let blob = client.get_resource(homeserver_id, &pubky_resource).await?;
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
            handlers::file::sync_put(file, key, files_path, &ingestor, client, homeserver_id).await
        }
        TranslatedPut::V1File { key, hash } => {
            handlers::file::sync_put_v1(key, &hash, files_path, &ingestor, client, homeserver_id)
                .await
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
