use std::collections::{HashMap, VecDeque};

use tokio::sync::Mutex;

use nexus_common::models::user::{PkdnsHomeserverResolver, PkdnsLookupError, PkdnsRecord};
use nexus_common::utils::test_utils::signed_packet_naming;
use pubky::{EventCursor, Keypair, PubkyResource, PublicKey};
use pubky_social_specs::PubkyId;
use pubky_watcher::{
    FeedReader, HsError, HsErrorKind, HsOp, ResourceReader, StreamEvent, StreamReader,
};

type UserEventsResult = Result<Vec<StreamEvent>, HsErrorKind>;

/// Homeserver client that serves scripted answers, without a network: every capability
/// the watcher uses, and the PKDNS lookup.
#[derive(Default)]
pub struct MockHomeserverClient {
    /// Lines the first `read_feed` returns. Later polls return none.
    lines: Mutex<Vec<String>>,

    /// The failure every poll returns instead, when set.
    poll_error: Option<HsErrorKind>,

    /// Homeserver IDs, cursors, and limits polled, in order.
    polls: Mutex<Vec<(String, u64, u16)>>,

    /// User event batches returned in fetch order.
    /// Useful when user ordering is not important and tests only care about processor flow.
    events: Mutex<VecDeque<UserEventsResult>>,

    /// User event batches returned by requested user ID.
    /// Useful when graph user ordering is intentionally not part of the assertion.
    user_events: Mutex<HashMap<String, UserEventsResult>>,

    /// Homeservers, user IDs, cursors, and limits requested from the mock, in fetch order.
    /// Useful for asserting the processor continued to, or stopped before, specific users.
    calls: Mutex<Vec<(String, String, u64, u16)>>,

    /// Bodies served by `read_resource` and `read_blob`, by URI. Any other URI is a 404.
    resources: HashMap<String, Vec<u8>>,

    /// Failures `read_resource` and `read_blob` answer instead, by URI. Checked before
    /// `resources`.
    resource_errors: HashMap<String, HsErrorKind>,

    /// Blob URIs `read_blob` and `read_blob_by_record` were asked for, in fetch order, served
    /// or not, so a test that asserts no download happened reads this.
    blob_fetches: Mutex<Vec<String>>,

    /// The homeserver each `read_resource` and `read_blob` was asked of, `None` for a
    /// `read_blob_by_record`, with the URI asked for, in fetch order.
    fetched_from: Mutex<Vec<(Option<String>, String)>>,

    /// The user whose record every lookup is answered with, and the homeserver
    /// it names, if any. None by default.
    homeserver_of: Option<(Keypair, Option<PubkyId>)>,

    /// Whether every homeserver lookup fails instead.
    homeserver_lookup_fails: bool,
}

impl MockHomeserverClient {
    pub fn with_lines(mut self, lines: Vec<String>) -> Self {
        *self.lines.get_mut() = lines;
        self
    }

    pub fn with_poll_error(mut self, kind: HsErrorKind) -> Self {
        self.poll_error = Some(kind);
        self
    }

    pub fn with_events(mut self, events: Vec<Vec<StreamEvent>>) -> Self {
        *self.events.get_mut() = events.into_iter().map(Ok).collect();
        self
    }

    pub fn with_results(mut self, results: Vec<UserEventsResult>) -> Self {
        *self.events.get_mut() = results.into();
        self
    }

    pub fn with_user_events(mut self, events: Vec<(String, Vec<StreamEvent>)>) -> Self {
        *self.user_events.get_mut() = events
            .into_iter()
            .map(|(user_id, events)| (user_id, Ok(events)))
            .collect();
        self
    }

    pub fn with_user_results(mut self, results: Vec<(String, UserEventsResult)>) -> Self {
        *self.user_events.get_mut() = results.into_iter().collect();
        self
    }

    pub fn with_homeserver_of(mut self, user: Keypair, hs: PubkyId) -> Self {
        self.homeserver_of = Some((user, Some(hs)));
        self
    }

    /// Answers every lookup with `user`'s record, which names no homeserver.
    pub fn with_record_naming_no_homeserver(mut self, user: Keypair) -> Self {
        self.homeserver_of = Some((user, None));
        self
    }

    pub fn with_failing_homeserver_lookup(mut self) -> Self {
        self.homeserver_lookup_fails = true;
        self
    }

    pub fn with_resource(mut self, uri: impl Into<String>, body: impl Into<Vec<u8>>) -> Self {
        self.resources.insert(uri.into(), body.into());
        self
    }

    /// A fetch of `uri` fails with `kind`, labelled as the real client labels a failed fetch:
    /// with the homeserver asked, or with the owner's key when none was.
    pub fn with_resource_error(mut self, uri: impl Into<String>, kind: HsErrorKind) -> Self {
        self.resource_errors.insert(uri.into(), kind);
        self
    }

    pub async fn polls(&self) -> Vec<(String, u64, u16)> {
        self.polls.lock().await.clone()
    }

    pub async fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .await
            .iter()
            .map(|(_, user_id, _, _)| user_id.clone())
            .collect()
    }

    pub async fn call_details(&self) -> Vec<(String, String, u64, u16)> {
        self.calls.lock().await.clone()
    }

    /// The blob URIs `read_blob` was asked for, in fetch order.
    pub async fn blob_fetches(&self) -> Vec<String> {
        self.blob_fetches.lock().await.clone()
    }

    /// The homeserver each resource and blob fetch was asked of, `None` when it was left to
    /// the owner's record, with the URI asked for, in fetch order.
    pub async fn fetched_from(&self) -> Vec<(Option<String>, String)> {
        self.fetched_from.lock().await.clone()
    }

    async fn record_fetch(&self, hs: Option<&PublicKey>, resource: &PubkyResource) {
        let asked = (hs.map(PublicKey::z32), resource.to_pubky_url());
        self.fetched_from.lock().await.push(asked);
    }
}

#[async_trait::async_trait]
impl PkdnsHomeserverResolver for MockHomeserverClient {
    async fn resolve_record(&self, _user_pk: &PublicKey) -> Result<PkdnsRecord, PkdnsLookupError> {
        if self.homeserver_lookup_fails {
            return Err(pubky_watcher::PkdnsLookupError::new("homeserver lookup failed").into());
        }
        Ok(match &self.homeserver_of {
            Some((user, homeserver)) => {
                PkdnsRecord::Published(signed_packet_naming(user, homeserver.as_ref(), 1))
            }
            None => PkdnsRecord::Missing,
        })
    }
}

#[async_trait::async_trait]
impl FeedReader for MockHomeserverClient {
    async fn read_feed(
        &self,
        hs: &PublicKey,
        cursor: EventCursor,
        limit: u16,
    ) -> Result<Vec<String>, HsError> {
        self.polls.lock().await.push((hs.z32(), cursor.id(), limit));
        if let Some(kind) = &self.poll_error {
            return Err(HsError::new(hs, HsOp::ReadFeed, kind.clone()));
        }
        Ok(std::mem::take(&mut *self.lines.lock().await))
    }
}

#[async_trait::async_trait]
impl StreamReader for MockHomeserverClient {
    async fn read_stream(
        &self,
        hs: &PublicKey,
        user: &PublicKey,
        cursor: EventCursor,
        limit: u16,
        _path: &str,
    ) -> Result<Vec<StreamEvent>, HsError> {
        let user_id = user.z32();
        self.calls
            .lock()
            .await
            .push((hs.z32(), user_id.clone(), cursor.id(), limit));

        let result = match self.user_events.lock().await.remove(&user_id) {
            Some(result) => result,
            // Once the queued results are exhausted, further fetches resolve to an
            // empty success. Tests that model a persistently failing user must queue
            // one result per expected fetch (see the 404 backoff tests).
            None => self
                .events
                .lock()
                .await
                .pop_front()
                .unwrap_or_else(|| Ok(Vec::new())),
        };

        result.map_err(|kind| HsError::new(hs, HsOp::ReadStream, kind))
    }
}

#[async_trait::async_trait]
impl ResourceReader for MockHomeserverClient {
    async fn read_resource(
        &self,
        hs: &PublicKey,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError> {
        self.record_fetch(Some(hs), resource).await;
        self.serve(Some(hs), resource, HsOp::ReadResource)
    }

    async fn read_blob(
        &self,
        hs: &PublicKey,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError> {
        self.record_fetch(Some(hs), resource).await;
        self.blob_fetches.lock().await.push(resource.to_pubky_url());
        self.serve(Some(hs), resource, HsOp::ReadBlob)
    }

    async fn read_blob_by_record(&self, resource: &PubkyResource) -> Result<Vec<u8>, HsError> {
        self.record_fetch(None, resource).await;
        self.blob_fetches.lock().await.push(resource.to_pubky_url());
        self.serve(None, resource, HsOp::ReadBlob)
    }
}

impl MockHomeserverClient {
    /// The scripted answer for `resource`: its failure, its body, or a 404. A failure is
    /// labelled with `op` and, as the real client labels it, with `hs`, the homeserver asked,
    /// or with the owner's key when none was.
    fn serve(
        &self,
        hs: Option<&PublicKey>,
        resource: &PubkyResource,
        op: HsOp,
    ) -> Result<Vec<u8>, HsError> {
        let url = resource.to_pubky_url();
        let failure = match (self.resource_errors.get(&url), self.resources.get(&url)) {
            (Some(kind), _) => kind.clone(),
            (None, Some(body)) => return Ok(body.clone()),
            (None, None) => HsErrorKind::NotFound(url),
        };
        let asked = hs.unwrap_or(&resource.owner);
        Err(HsError::new(asked, op, failure))
    }
}
