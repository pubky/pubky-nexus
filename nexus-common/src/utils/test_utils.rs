//! # Test Utilities
//!
//! Shared helpers for unit and integration tests.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use tokio::sync::oneshot;

use pubky::pkarr::dns::{rdata::SVCB, Name};
use pubky::pkarr::{SignedPacket, Timestamp};
use pubky::{Keypair, PublicKey};
use pubky_social_specs::PubkyId;

use crate::db::kv::{RedisError, RedisResult};
use crate::models::error::{ModelError, ModelResult};
use crate::models::user::{PkdnsHomeserverResolver, PkdnsLookupError, PkdnsRecord, UserIngestor};

/// Authors whose resource changes feed del lines fail right after they are appended: see
/// [`fail_feed_dels_after_append`].
static FEED_DEL_FAULTS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Makes every del line of `author` appended to the resource changes feed report a Redis
/// error once it is in the list, as a handler that stops between its append and its graph
/// delete does, until it is called again with `fail` false.
pub fn fail_feed_dels_after_append(author: &str, fail: bool) {
    let mut faults = FEED_DEL_FAULTS.lock().unwrap();
    if fail {
        faults.insert(author.to_string());
    } else {
        faults.remove(author);
    }
}

/// The error [`fail_feed_dels_after_append`] injects for `author`, if any.
pub(crate) fn feed_del_fault(author: &str) -> RedisResult<()> {
    if FEED_DEL_FAULTS.lock().unwrap().contains(author) {
        return Err(RedisError::IoError(
            "injected failure after a del append".into(),
        ));
    }
    Ok(())
}

/// A point in the external reference work of a post where a test can hold its handler: see
/// [`pause_references`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferencePause {
    /// The start of `references::stage`, right after the post write it reconciles.
    Stage,
    /// In `references::flush`, after it read the outbox and before it appends it.
    Flush,
}

type PauseSignals = (oneshot::Sender<()>, oneshot::Receiver<()>);

/// Pauses armed by [`pause_references`], per point and author.
static REFERENCE_PAUSES: LazyLock<Mutex<HashMap<(ReferencePause, String), PauseSignals>>> =
    LazyLock::new(Default::default);

/// Holds the next handler of `author`'s posts that reaches `point`, once. Returns a receiver
/// that resolves when one reached it, and the sender that lets it go on.
pub fn pause_references(
    point: ReferencePause,
    author: &str,
) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (reached_tx, reached_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    REFERENCE_PAUSES
        .lock()
        .unwrap()
        .insert((point, author.to_string()), (reached_tx, release_rx));
    (reached_rx, release_tx)
}

/// A point in a post's reference work and the list writes after it where a test can make it
/// fail: see [`fail_references`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferenceFault {
    /// Before the stage: nothing of the post's references is written.
    BeforeStage,
    /// After the stage and its feed append: the edges, the revision and the feed are written,
    /// and the handler stops before it reads them back into Redis.
    AfterSync,
    /// In a root post's list writes, after its timelines and before it leaves its author's
    /// replies.
    BeforeRepliesRemoval,
    /// In a post's hard delete, after its steps that run once (the parent's score, the
    /// notifications) and before its cached details and lists go.
    BeforeDetailsDelete,
}

/// Faults armed by [`fail_references`], per point and author.
static REFERENCE_FAULTS: LazyLock<Mutex<HashSet<(ReferenceFault, String)>>> =
    LazyLock::new(Default::default);

/// Makes every handler of `author`'s posts that reaches `point` fail there, as a crash or a
/// lost connection would, until it is called again with `fail` false.
pub fn fail_references(point: ReferenceFault, author: &str, fail: bool) {
    let mut faults = REFERENCE_FAULTS.lock().unwrap();
    if fail {
        faults.insert((point, author.to_string()));
    } else {
        faults.remove(&(point, author.to_string()));
    }
}

/// The error [`fail_references`] injects for `author` at `point`, if any.
pub(crate) fn reference_fault(point: ReferenceFault, author: &str) -> ModelResult<()> {
    if REFERENCE_FAULTS
        .lock()
        .unwrap()
        .contains(&(point, author.to_string()))
    {
        return Err(ModelError::Generic(format!(
            "injected reference failure at {point:?}"
        )));
    }
    Ok(())
}

/// Waits at `point` if [`pause_references`] armed it for `author`.
pub(crate) async fn reference_pause(point: ReferencePause, author: &str) {
    let armed = REFERENCE_PAUSES
        .lock()
        .unwrap()
        .remove(&(point, author.to_string()));
    if let Some((reached, release)) = armed {
        let _ = reached.send(());
        let _ = release.await;
    }
}

/// A canonical z-base32 id whose bytes are no Ed25519 curve point: it parses as a [`PubkyId`],
/// but never as a [`PublicKey`].
pub const NOT_A_PUBLIC_KEY: &str = "yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyo";

/// Generates a random public key.
pub fn random_pk() -> PublicKey {
    Keypair::random().public_key()
}

/// Generates a random z32-encoded public key, usable as a user or HS ID.
pub fn random_pubky_id() -> PubkyId {
    PubkyId::from(random_pk())
}

/// A PKDNS packet signed by `keypair` at `timestamp` (microseconds), naming
/// `homeserver` in its `_pubky` record, or naming none.
pub fn signed_packet_naming(
    keypair: &Keypair,
    homeserver: Option<&PubkyId>,
    timestamp: u64,
) -> SignedPacket {
    let builder = SignedPacket::builder().timestamp(Timestamp::from(timestamp));
    let builder = match homeserver {
        Some(homeserver) => builder.https(
            Name::try_from("_pubky").expect("valid name"),
            SVCB::new(0, homeserver.as_ref().try_into().expect("valid target")),
            3600,
        ),
        None => builder,
    };
    builder.sign(keypair).expect("a signed packet")
}

/// A PKDNS resolver that finds no record for any user, without a network.
struct NoRecordResolver;

#[async_trait::async_trait]
impl PkdnsHomeserverResolver for NoRecordResolver {
    async fn resolve_record(&self, _user_pk: &PublicKey) -> Result<PkdnsRecord, PkdnsLookupError> {
        Ok(PkdnsRecord::Missing)
    }
}

/// Default user ingestor for tests: empty HS blacklist (ingest everything), and no lookups:
/// every user publishes no homeserver, so no unknown user is ingested. A test that needs
/// a lookup builds its ingestor over its own client.
pub fn default_ingestor_tests() -> Arc<UserIngestor> {
    Arc::new(UserIngestor::new([], Arc::new(NoRecordResolver)))
}
