use crate::errors::EventProcessorError;
use nexus_common::models::{
    error::{ModelError, ModelResult},
    post::{PostDetails, PostKind, PostRelationships},
    user::IngestOutcome,
};
use std::hash::{BuildHasher, Hash, RandomState};
use std::sync::LazyLock;
use tokio::sync::{Mutex, MutexGuard};

/// Classifies the outcome of a best-effort user ingestion attempted while
/// handling an [`OperationOutcome::MissingDependency`](nexus_common::db::OperationOutcome::MissingDependency).
///
/// Propagates the failures no retry can cure, so the event is dropped instead of
/// churning in the retry queue: [`ModelError::HsBlacklisted`] becomes the non-retryable
/// [`EventProcessorError::HsBlacklisted`], and [`ModelError::InvalidInput`], an id that is
/// no public key, becomes [`EventProcessorError::SpecValidation`]. The outcome, and any
/// other ingestion error, is swallowed: the handler returns `MissingDependency` anyway, and
/// the next retry re-attempts the ingestion. (`maybe_ingest_user` already logs the
/// underlying failure.)
pub(super) fn fail_on_permanent_ingest_error(
    ingest_result: ModelResult<IngestOutcome>,
) -> Result<(), EventProcessorError> {
    match ingest_result {
        Err(e @ (ModelError::HsBlacklisted { .. } | ModelError::InvalidInput(_))) => Err(e.into()),
        _ => Ok(()),
    }
}

/// The most chars of a user-supplied string an error message embeds.
const MESSAGE_TEXT_MAX_CHARS: usize = 256;

/// `text` cut to [`MESSAGE_TEXT_MAX_CHARS`] on a char boundary, with `…` when cut, so a message
/// that quotes an address stays bounded whatever the author wrote.
pub(crate) fn bounded(text: &str) -> String {
    match text.char_indices().nth(MESSAGE_TEXT_MAX_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// The hasher of [`lock_stripe`]: random keys, drawn once per process.
static LOCK_STRIPE_HASHER: LazyLock<RandomState> = LazyLock::new(RandomState::new);

/// The stripe, out of `stripes`, of a lock keyed by `key`. Its hasher's keys are random and
/// drawn once per process, so a key keeps its stripe for the process's life and nobody can
/// compute it from outside: a writer cannot pick an id that shares another's stripe to delay
/// that other's events.
pub(crate) fn lock_stripe(key: impl Hash, stripes: usize) -> usize {
    (LOCK_STRIPE_HASHER.hash_one(key) % stripes as u64) as usize
}

/// A fixed set of locks, one per stripe; a key's lock is the stripe [`lock_stripe`] picks.
pub(crate) struct StripedLocks(Vec<Mutex<()>>);

impl StripedLocks {
    pub(crate) fn new(stripes: usize) -> Self {
        Self((0..stripes).map(|_| Mutex::new(())).collect())
    }

    /// Waits for the lock of `key`, held until the guard drops.
    pub(crate) async fn lock(&self, key: impl Hash) -> MutexGuard<'_, ()> {
        self.0[lock_stripe(key, self.0.len())].lock().await
    }
}

/// Checks if a post is a reply based on its relationships.
/// # Arguments
/// * `author_id` - The ID of the author of the post
/// * `post_id` - The ID of the post to check
pub(super) async fn post_relationships_is_reply(
    author_id: &str,
    post_id: &str,
) -> Result<bool, EventProcessorError> {
    match PostRelationships::get_by_id(author_id, post_id).await? {
        Some(relationship) => Ok(relationship.replied.is_some()),
        // If the post does not exist, it is treated as a reply to avoid incorrect assumptions
        None => Ok(true),
    }
}

/// The post's kind; a missing target reads back as `Unknown`.
pub async fn post_kind(author_id: &str, post_id: &str) -> Result<PostKind, EventProcessorError> {
    Ok(PostDetails::get_by_id(author_id, post_id)
        .await?
        .map(|details| details.kind)
        .unwrap_or(PostKind::Unknown))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_ingest_errors_drop_the_event() {
        let blacklisted =
            fail_on_permanent_ingest_error(Err(ModelError::HsBlacklisted { hs_id: "hs".into() }));
        assert!(
            matches!(blacklisted, Err(EventProcessorError::HsBlacklisted { .. })),
            "{blacklisted:?}"
        );

        let invalid = fail_on_permanent_ingest_error(Err(ModelError::InvalidInput("id".into())));
        assert!(
            matches!(invalid, Err(EventProcessorError::SpecValidation(_))),
            "{invalid:?}"
        );
    }

    /// A failure a retry may cure leaves the handler to report its missing dependency.
    #[test]
    fn other_ingest_outcomes_are_swallowed() {
        assert!(fail_on_permanent_ingest_error(Ok(IngestOutcome::AlreadyKnown)).is_ok());
        assert!(fail_on_permanent_ingest_error(Err(ModelError::Generic("dht".into()))).is_ok());
    }

    #[test]
    fn lock_stripe_is_in_range_and_stable_within_the_process() {
        for stripes in [1, 7, 1024] {
            for key in ["", "alice", "bob"] {
                let stripe = lock_stripe(key, stripes);
                assert!(stripe < stripes, "{key:?}: {stripe} of {stripes}");
                assert_eq!(lock_stripe(key, stripes), stripe, "{key:?}");
            }
        }
        // Not the fixed keys of `DefaultHasher::new()`, which anyone can compute: the two agree
        // on a key's full hash only by chance.
        use std::hash::{DefaultHasher, Hasher};
        let mut fixed = DefaultHasher::new();
        "alice".hash(&mut fixed);
        assert_ne!(
            lock_stripe("alice", usize::MAX) as u64,
            fixed.finish() % usize::MAX as u64
        );
    }

    #[test]
    fn bounded_keeps_short_text_and_cuts_long_text_on_a_char_boundary() {
        assert_eq!(bounded("pubky://short"), "pubky://short");
        let exact = "é".repeat(MESSAGE_TEXT_MAX_CHARS);
        assert_eq!(bounded(&exact), exact);
        let long = "é".repeat(MESSAGE_TEXT_MAX_CHARS + 10);
        assert_eq!(bounded(&long), format!("{exact}…"));
    }
}
