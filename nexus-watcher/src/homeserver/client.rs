use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::{FutureExt, Stream, StreamExt};
use nexus_common::db::PubkyClientResult;
use nexus_common::models::user::{pkdns_record_of, PkdnsHomeserverResolver, PkdnsRecord};
use nexus_common::WatcherConfig;
use pubky::{EventCursor, Method, Pubky, PubkyResource, PublicKey};
use pubky_social_specs::PubkyId;
use tracing::{debug, error};
use url::Url;

use super::fetch::{fetch_capped, read_stream_capped, MAX_ERROR_BODY, MAX_RESOURCE_SIZE};
use super::path_filters::PathFilterSupport;
use super::{HsError, HsErrorKind, HsOp};
use crate::events::{path_filters, EventType};

/// How long a homeserver's answer to `GET /info` is waited for. The reads of its users wait
/// with it.
const INFO_TIMEOUT: Duration = Duration::from_secs(10);

/// One event from a homeserver's per-user `/events-stream`: all the key-based
/// processor needs from it.
#[derive(Debug, Clone)]
pub struct HsStreamEvent {
    pub event_type: EventType,
    pub cursor: u64,
    owner: PublicKey,
    uri: String,
}

impl HsStreamEvent {
    pub fn new(event_type: EventType, resource: &PubkyResource, cursor: u64) -> Self {
        Self {
            event_type,
            cursor,
            owner: resource.owner.clone(),
            uri: resource.to_pubky_url(),
        }
    }

    /// Owner of [`Self::uri`], checked against the user whose stream the event is on.
    /// Both come from one resource, so they cannot disagree.
    pub fn owner(&self) -> &PublicKey {
        &self.owner
    }

    /// The resource's `pubky://` URI.
    pub fn uri(&self) -> &str {
        &self.uri
    }
}

impl From<pubky::Event> for HsStreamEvent {
    fn from(event: pubky::Event) -> Self {
        Self::new(event.event_type.into(), &event.resource, event.cursor.id())
    }
}

/// Every HTTP call the watcher makes to a homeserver.
///
/// A failure is labelled with `hs`, the homeserver asked, or for a blob asked of none with
/// its owner's key.
///
/// It also resolves the homeserver a user publishes ([`PkdnsHomeserverResolver`]), for the
/// user ingestor and the periodic user-to-homeserver resolver.
#[async_trait::async_trait]
pub trait HomeserverClient: PkdnsHomeserverResolver + Send + Sync + 'static {
    /// Per-user `GET /events-stream?user=<pk>:<cursor>&limit=`, not live, with the `path=`
    /// filters [`path_filters`] gives for `hs`: the folders Nexus reads, the user's events
    /// elsewhere not being sent, or all of `/pub/` for a homeserver that may read one filter.
    /// At most `limit` events are returned.
    async fn user_events(
        &self,
        hs: &PubkyId,
        user: &PublicKey,
        cursor: u64,
        limit: u16,
    ) -> Result<Vec<HsStreamEvent>, HsError>;

    /// The JSON resource at `resource`, capped at [`MAX_RESOURCE_SIZE`], read from `hs`, the
    /// homeserver whose stream delivered its event.
    async fn get_resource(
        &self,
        hs: &PubkyId,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError>;

    /// The blob at `resource`, capped at the configured `max_file_size`. Read from `hs` when
    /// given, else from the homeserver its owner publishes.
    async fn get_blob(
        &self,
        hs: Option<&PubkyId>,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError>;
}

/// [`HomeserverClient`] over the Pubky SDK.
pub struct PubkyHomeserverClient {
    pubky: Arc<Pubky>,
    max_file_size: u64,
    path_filter_support: PathFilterSupport,
}

impl PubkyHomeserverClient {
    pub fn new(pubky: Arc<Pubky>, max_file_size: u64) -> Self {
        Self {
            pubky,
            max_file_size,
            path_filter_support: PathFilterSupport::default(),
        }
    }

    /// Builds a client over `pubky`, with the file size limit of `config`.
    pub fn from_config(pubky: Arc<Pubky>, config: &WatcherConfig) -> Self {
        Self::new(pubky, config.max_file_size)
    }

    /// The GET of `resource` on `hs`, or on the homeserver its owner publishes when `hs` is
    /// `None`, not sent yet.
    ///
    /// The SDK picks the transport, the homeserver's direct endpoint or its ICANN domain
    /// when that endpoint is unreachable, and rewrites the URL for a homeserver that does
    /// not serve `/storage/<owner>/...`, naming the owner in `pubky-host` itself.
    async fn storage_request(
        &self,
        hs: Option<&PubkyId>,
        resource: &PubkyResource,
    ) -> Result<reqwest::RequestBuilder, HsErrorKind> {
        let url = storage_url(hs, resource)?;
        self.request(url).await
    }

    /// A GET of `url`, a homeserver's or a user's, with the transport the SDK resolves for it.
    async fn request(&self, url: Url) -> Result<reqwest::RequestBuilder, HsErrorKind> {
        self.pubky
            .client()
            .request_async(Method::GET, url)
            .await
            .map_err(HsErrorKind::from_sdk)
    }

    /// GETs `resource` from `hs`, or from the homeserver its owner publishes when `hs` is
    /// `None`, returning a 2xx response for the caller to read under its cap.
    async fn get(
        &self,
        hs: Option<&PubkyId>,
        resource: &PubkyResource,
    ) -> Result<reqwest::Response, HsErrorKind> {
        let response = send(self.storage_request(hs, resource).await?).await?;
        successful(response).await
    }

    /// Whether `hs` answers `GET /info` with its features, as a homeserver does from 0.11 on.
    /// One that cannot be asked, or does not answer in [`INFO_TIMEOUT`], counts as one that
    /// does not.
    async fn answers_info(&self, hs: &PubkyId) -> bool {
        let answer = async { send(self.request(info_url(hs)?).await?).await };
        answers_with_features(hs, answer).await
    }

    /// The path filters of a request for the events of a user of `hs`: the folders Nexus
    /// reads when `hs` reads every filter of a request, and all of `/pub/` when it may not.
    async fn path_filters_for(&self, hs: &PubkyId) -> Vec<String> {
        let reads_every_filter = self
            .path_filter_support
            .reads_every_filter(hs, || self.answers_info(hs))
            .await;
        path_filters(reads_every_filter)
    }

    /// One `/events-stream` request, without retries.
    async fn fetch_user_events(
        &self,
        hs: &PubkyId,
        user: &PublicKey,
        cursor: u64,
        limit: u16,
    ) -> Result<Vec<HsStreamEvent>, HsErrorKind> {
        let hs_pk = hs.to_public_key().map_err(HsErrorKind::malformed)?;
        // We are building the stream without the live flag, so it performs an HTTP GET and closes.
        // See rustdoc of EventStreamBuilder::live()
        let mut request = self
            .pubky
            .event_stream_for(&hs_pk)
            .add_users(vec![(user, Some(EventCursor::new(cursor)))])
            .map_err(HsErrorKind::from_sdk)?
            .limit(limit);
        // The homeserver sends the events under any of the paths asked for.
        for path in self.path_filters_for(hs).await {
            request = request.path(path);
        }
        let mut stream = request
            .subscribe()
            .await
            .map_err(HsErrorKind::from_sdk)
            .inspect_err(|e| error!(error = %e, "Failed to subscribe to event stream"))?;

        read_user_events(&mut stream, limit, hs, user).await
    }
}

/// The URL of the features `hs` supports, addressed to its key as a storage request is.
fn info_url(hs: &PubkyId) -> Result<Url, HsErrorKind> {
    Url::parse(&format!("https://{hs}/info")).map_err(HsErrorKind::malformed)
}

/// Whether `answer`, that of `hs` to `GET /info`, lists its features. It is waited for no
/// longer than [`INFO_TIMEOUT`]: a homeserver that holds the request open must not hold up
/// the reads of its users.
async fn answers_with_features(
    hs: &PubkyId,
    answer: impl Future<Output = Result<reqwest::Response, HsErrorKind>>,
) -> bool {
    match tokio::time::timeout(INFO_TIMEOUT, lists_features(answer)).await {
        Ok(Ok(())) => true,
        Ok(Err(reason)) => {
            debug!(homeserver = %hs, %reason, "No features in the answer to /info");
            false
        }
        Err(_) => {
            debug!(homeserver = %hs, "No answer to /info in time");
            false
        }
    }
}

/// `Ok` when `answer` is a 2xx response whose body lists features, `{"features": [...]}`:
/// the answer to `GET /info` of a homeserver from 0.11 on. An older one has no such route,
/// and answers with an error or with something else. `Err` says what came in its place.
async fn lists_features(
    answer: impl Future<Output = Result<reqwest::Response, HsErrorKind>>,
) -> Result<(), String> {
    let response = answer.await.map_err(|kind| kind.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    // A JSON resource like any other, and capped as one.
    let body = fetch_capped(response, MAX_RESOURCE_SIZE as u64)
        .await
        .map_err(|kind| kind.to_string())?;
    let lists_features = serde_json::from_slice::<serde_json::Value>(&body)
        .is_ok_and(|info| info.get("features").is_some_and(|f| f.is_array()));
    if lists_features {
        Ok(())
    } else {
        Err("a body that lists no features".to_string())
    }
}

/// Reads at most `limit` events of an `/events-stream` response. A homeserver that holds
/// the connection open once it has sent them is not waited for; one that has already sent
/// more than asked is logged, and the excess dropped. Pubky uses SSE framing regardless of
/// `EventStreamBuilder::live()`, so a failure after the response headers arrives as a
/// stream item, which fails the read as a transport error.
async fn read_user_events<S>(
    stream: &mut S,
    limit: u16,
    hs: &PubkyId,
    user: &PublicKey,
) -> Result<Vec<HsStreamEvent>, HsErrorKind>
where
    S: Stream<Item = pubky::Result<pubky::Event>> + Unpin,
{
    let limit = limit as usize;
    let mut events = Vec::with_capacity(limit);
    while events.len() < limit {
        let Some(result) = stream.next().await else {
            break;
        };
        let event = result.map_err(HsErrorKind::transport)?;
        events.push(HsStreamEvent::from(event));
    }

    // Polled once, never awaited: only an event that has already arrived counts.
    let sent_more =
        events.len() == limit && matches!(stream.next().now_or_never(), Some(Some(Ok(_))));
    if sent_more {
        error!(
            user_pk = %user.z32(),
            hs_pk = %hs,
            limit,
            "Event stream returned more than the requested limit; ignoring the excess"
        );
    }

    Ok(events)
}

#[async_trait::async_trait]
impl PkdnsHomeserverResolver for PubkyHomeserverClient {
    async fn resolve_record(&self, user_pk: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
        pkdns_record_of(&self.pubky, user_pk).await
    }
}

#[async_trait::async_trait]
impl HomeserverClient for PubkyHomeserverClient {
    async fn user_events(
        &self,
        hs: &PubkyId,
        user: &PublicKey,
        cursor: u64,
        limit: u16,
    ) -> Result<Vec<HsStreamEvent>, HsError> {
        user_events_with(hs, self.fetch_user_events(hs, user, cursor, limit)).await
    }

    async fn get_resource(
        &self,
        hs: &PubkyId,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError> {
        get_resource_with(hs, self.get(Some(hs), resource)).await
    }

    async fn get_blob(
        &self,
        hs: Option<&PubkyId>,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError> {
        let asked = asked_of(hs, resource);
        get_blob_with(&asked, self.max_file_size, self.get(hs, resource)).await
    }
}

/// Sends `request`, classifying a failure to get an answer.
async fn send(request: reqwest::RequestBuilder) -> Result<reqwest::Response, HsErrorKind> {
    request
        .send()
        .await
        .map_err(|e| HsErrorKind::from_reqwest(&e))
}

/// Fetches a user's events with `fetch`, and labels a failure as the `/events-stream`
/// request's, which decides that it ends the user's read. A rate-limited request is not
/// retried here: the user's task reads them again after the wait its `Retry-After` asked for,
/// or after its backoff when it named none.
async fn user_events_with(
    hs: &PubkyId,
    fetch: impl Future<Output = Result<Vec<HsStreamEvent>, HsErrorKind>>,
) -> Result<Vec<HsStreamEvent>, HsError> {
    fetch
        .await
        .map_err(|kind| HsError::new(hs, HsOp::UserEvents, kind))
}

/// Reads a resource fetch's body, at most [`MAX_RESOURCE_SIZE`], labelling a failure as a
/// resource's on `asked`, which keeps it one event's failure.
async fn get_resource_with(
    asked: &PubkyId,
    fetch: impl Future<Output = Result<reqwest::Response, HsErrorKind>>,
) -> Result<Vec<u8>, HsError> {
    read_capped(fetch, MAX_RESOURCE_SIZE as u64)
        .await
        .map_err(|kind| HsError::new(asked, HsOp::GetResource, kind))
}

/// Reads a blob fetch's body, at most `max` bytes, labelling a failure as a blob's on
/// `asked`, which keeps it one event's failure.
async fn get_blob_with(
    asked: &PubkyId,
    max: u64,
    fetch: impl Future<Output = Result<reqwest::Response, HsErrorKind>>,
) -> Result<Vec<u8>, HsError> {
    read_capped(fetch, max)
        .await
        .map_err(|kind| HsError::new(asked, HsOp::GetBlob, kind))
}

async fn read_capped(
    fetch: impl Future<Output = Result<reqwest::Response, HsErrorKind>>,
    max: u64,
) -> Result<Vec<u8>, HsErrorKind> {
    fetch_capped(fetch.await?, max).await
}

/// The key a failed fetch of `resource` is labelled with: the homeserver asked, or the
/// owner's when the fetch was left to their record, since resolving the homeserver it names
/// would cost a PKARR query on every failure.
fn asked_of(hs: Option<&PubkyId>, resource: &PubkyResource) -> PubkyId {
    hs.cloned()
        .unwrap_or_else(|| PubkyId::from(resource.owner.clone()))
}

/// The storage URL of `resource`, `https://<host>/storage/<owner>/<path>`. The host is `hs`
/// when given, so the request goes to that homeserver whatever the owner's record names and
/// its connection is pooled under the homeserver's key; else the owner's `_pubky` name, which
/// the SDK resolves through their record.
fn storage_url(hs: Option<&PubkyId>, resource: &PubkyResource) -> Result<Url, HsErrorKind> {
    let mut url = resource.to_transport_url().map_err(HsErrorKind::from_sdk)?;
    if let Some(hs) = hs {
        url.set_host(Some(hs)).map_err(HsErrorKind::malformed)?;
    }
    Ok(url)
}

/// `response` when its status is 2xx; else the failure its status stands for, with at most
/// [`MAX_ERROR_BODY`] bytes of the body read.
async fn successful(response: reqwest::Response) -> Result<reqwest::Response, HsErrorKind> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let (body, _) = read_stream_capped(response.bytes_stream(), MAX_ERROR_BODY)
        .await
        .unwrap_or_default();
    // No wait is read from a refused fetch: only a rate-limited `/events-stream` request, which
    // the SDK makes, sets when its user is read again.
    Err(HsErrorKind::from_status(status, &body, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const HS_ID: &str = "1hb71xx9km3f4pw5izsy1gn19ff1uuuqonw4mcygzobwkryujoiy";

    fn hs_id() -> PubkyId {
        PubkyId::try_from(HS_ID).expect("valid test Pubky ID")
    }

    fn response(status: u16, body: impl Into<reqwest::Body>) -> reqwest::Response {
        let response = http::Response::builder()
            .status(status)
            .body(body.into())
            .expect("valid response");
        reqwest::Response::from(response)
    }

    // --- storage_url ---

    fn resource_of(owner: &PublicKey, path: &str) -> PubkyResource {
        PubkyResource::new(owner.clone(), path).expect("valid path")
    }

    /// Asked of a homeserver, a resource is addressed to that homeserver's key, with its
    /// owner in the path, so neither the owner's record nor a connection pooled under the
    /// owner's name decides where the request goes.
    #[test]
    fn storage_url_addresses_the_homeserver_with_the_owner_in_the_path() {
        let owner = pubky::Keypair::random().public_key();
        let resource = resource_of(&owner, "/pub/pubky.app/posts/0001");

        let url = storage_url(Some(&hs_id()), &resource).unwrap();

        assert_eq!(
            url.as_str(),
            format!(
                "https://{HS_ID}/storage/{}/pub/pubky.app/posts/0001",
                owner.z32()
            )
        );
    }

    /// Asked of no homeserver, a resource is addressed to its owner's `_pubky` name, which
    /// the SDK resolves through their record.
    #[test]
    fn storage_url_without_a_homeserver_addresses_the_owner() {
        let owner = pubky::Keypair::random().public_key();
        let resource = resource_of(&owner, "/pub/pubky.app/blobs/0001");

        let url = storage_url(None, &resource).unwrap();

        let owner = owner.z32();
        assert_eq!(
            url.as_str(),
            format!("https://_pubky.{owner}/storage/{owner}/pub/pubky.app/blobs/0001")
        );
    }

    /// A path keeps the SDK's encoding when the host is replaced.
    #[test]
    fn storage_url_keeps_the_path_encoding() {
        let owner = pubky::Keypair::random().public_key();
        let resource = resource_of(&owner, "/pub/example.com/a file?.txt");

        let asked = storage_url(Some(&hs_id()), &resource).unwrap();
        let by_record = storage_url(None, &resource).unwrap();

        assert_eq!(asked.path(), by_record.path());
        assert!(asked.path().ends_with("/a%20file%3F.txt"), "{asked}");
        assert_eq!(asked.query(), None);
    }

    // --- storage_request ---

    /// A port on this host that refuses connections: bound, then released.
    fn refusing_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        listener.local_addr().expect("a bound address").port()
    }

    /// A client over the SDK whose only PKARR knowledge is `homeserver`'s record: a direct
    /// endpoint on `direct_port` of this host and the ICANN domain `domain` on `icann_port`.
    /// No DHT and no relay are reachable, so nothing but the seeded cache answers.
    fn client_knowing(
        homeserver: &pubky::Keypair,
        direct_port: u16,
        (domain, icann_port): (&str, u16),
    ) -> PubkyHomeserverClient {
        use pubky::pkarr::dns::rdata::SVCB;
        use pubky::pkarr::{Cache, InMemoryCache, SignedPacket};

        let mut direct = SVCB::new(1, ".".try_into().unwrap());
        direct.set_port(direct_port);
        let mut icann = SVCB::new(10, domain.try_into().unwrap());
        icann.set_port(icann_port);
        let packet = SignedPacket::builder()
            .https(".".try_into().unwrap(), direct, 3600)
            .https(".".try_into().unwrap(), icann, 3600)
            .address(".".try_into().unwrap(), "127.0.0.1".parse().unwrap(), 3600)
            .sign(homeserver)
            .expect("a signed packet");

        let cache = Arc::new(InMemoryCache::new(std::num::NonZeroUsize::MIN));
        cache.put(&packet.public_key().into(), &packet);
        let mut builder = pubky::PubkyHttpClient::builder();
        builder.pkarr(|pkarr| {
            pkarr
                .no_default_network()
                .bootstrap(&["127.0.0.1:1"])
                .cache(cache)
        });
        let sdk = pubky::Pubky::with_client(builder.build().expect("an SDK client"));
        PubkyHomeserverClient::new(Arc::new(sdk), 1024)
    }

    /// A homeserver whose direct endpoint refuses connections is asked over its ICANN
    /// domain. This one answers no `/info` either, as a homeserver older than 0.12, so the
    /// path is the legacy one and the owner is named in `pubky-host`, once.
    #[tokio::test]
    async fn content_of_a_homeserver_unreachable_directly_is_asked_over_its_icann_domain() {
        let homeserver = pubky::Keypair::random();
        let hs = PubkyId::from(homeserver.public_key());
        let icann_port = refusing_port();
        let client = client_knowing(&homeserver, refusing_port(), ("localhost", icann_port));
        let owner = pubky::Keypair::random().public_key();
        let resource = resource_of(&owner, "/pub/pubky.app/posts/0001");

        let request = client
            .storage_request(Some(&hs), &resource)
            .await
            .expect("a request")
            .build()
            .expect("a built request");

        assert_eq!(request.url().host_str(), Some("localhost"));
        assert_eq!(request.url().port(), Some(icann_port));
        assert_eq!(request.url().path(), "/pub/pubky.app/posts/0001");
        let owners: Vec<_> = request.headers().get_all("pubky-host").iter().collect();
        assert_eq!(owners, [owner.z32().as_str()]);
    }

    // --- answers_info / lists_features ---

    #[test]
    fn info_is_asked_of_the_homeservers_key() {
        assert_eq!(
            info_url(&hs_id()).unwrap().as_str(),
            format!("https://{HS_ID}/info")
        );
    }

    /// A homeserver from 0.11 on answers `/info` with its features, which may be none.
    #[tokio::test]
    async fn an_answer_that_lists_features_is_recognised() {
        for body in [
            r#"{"features":["path-addressed-storage","webdav-locks"]}"#,
            r#"{"features":[]}"#,
            r#"{"features":["a"],"more":1}"#,
        ] {
            let answer = lists_features(async { Ok(response(200, body)) }).await;

            assert_eq!(answer, Ok(()), "{body}");
        }
    }

    /// Anything else is not such an answer: another body, a refusal, no answer at all.
    #[tokio::test]
    async fn an_answer_without_features_is_not_taken_for_one() {
        for body in [
            "Pubky Homeserver",
            "",
            "{}",
            r#"["features"]"#,
            r#"{"features":"all"}"#,
        ] {
            let answer = lists_features(async { Ok(response(200, body)) }).await;

            assert!(answer.is_err(), "{body}");
        }

        let features = r#"{"features":[]}"#;
        for status in [400u16, 401, 404, 429, 500] {
            let answer = lists_features(async { Ok(response(status, features)) }).await;

            assert_eq!(
                answer,
                Err(format!(
                    "HTTP {}",
                    http::StatusCode::from_u16(status).unwrap()
                ))
            );
        }

        let unreachable = async { Err(HsErrorKind::transport("connection refused")) };
        assert!(lists_features(unreachable).await.is_err());
    }

    /// The answer is read up to [`MAX_RESOURCE_SIZE`] bytes and no further.
    #[tokio::test]
    async fn an_answer_too_large_to_be_a_list_of_features_is_not_read() {
        let padded = |len: usize| {
            let mut body = r#"{"features":[]"#.to_string();
            body.push_str(&" ".repeat(len - body.len() - 1));
            body.push('}');
            body
        };

        let at_cap = padded(MAX_RESOURCE_SIZE);
        assert_eq!(
            lists_features(async { Ok(response(200, at_cap)) }).await,
            Ok(())
        );

        let over_cap = padded(MAX_RESOURCE_SIZE + 1);
        assert!(lists_features(async { Ok(response(200, over_cap)) })
            .await
            .is_err());
    }

    /// A homeserver that holds `/info` open is waited for [`INFO_TIMEOUT`] and no longer,
    /// and counts as one that does not answer. One that answers is not waited for.
    #[tokio::test(start_paused = true)]
    async fn an_answer_to_info_is_waited_for_no_longer_than_the_timeout() {
        let asked = tokio::time::Instant::now();
        assert!(!answers_with_features(&hs_id(), futures::future::pending()).await);
        assert_eq!(asked.elapsed(), INFO_TIMEOUT);

        let asked = tokio::time::Instant::now();
        let features = async { Ok(response(200, r#"{"features":[]}"#)) };
        assert!(answers_with_features(&hs_id(), features).await);
        assert!(!answers_with_features(&hs_id(), async { Ok(response(404, "")) }).await);
        assert_eq!(asked.elapsed(), Duration::ZERO);
    }

    /// A homeserver that cannot be reached is not taken to read every path filter.
    #[tokio::test]
    async fn a_homeserver_that_cannot_be_asked_does_not_answer_info() {
        let homeserver = pubky::Keypair::random();
        let hs = PubkyId::from(homeserver.public_key());
        let client = client_knowing(&homeserver, refusing_port(), ("localhost", refusing_port()));

        assert!(!client.answers_info(&hs).await);
    }

    /// A homeserver that does not answer `/info` is asked for all of `/pub/`: it may read
    /// one path filter of a request, and would send the events of one folder alone.
    #[tokio::test]
    async fn a_homeserver_that_does_not_answer_info_is_asked_for_all_of_pub() {
        let homeserver = pubky::Keypair::random();
        let hs = PubkyId::from(homeserver.public_key());
        let client = client_knowing(&homeserver, refusing_port(), ("localhost", refusing_port()));

        assert_eq!(client.path_filters_for(&hs).await, ["/pub/"]);
    }

    // --- successful ---

    /// A 2xx response is handed on with its body unread.
    #[tokio::test]
    async fn a_2xx_response_is_handed_on_unread() {
        let handed_on = successful(response(200, "body")).await.unwrap();

        assert_eq!(handed_on.text().await.unwrap(), "body");
    }

    /// Each status lands on its own kind, so a 429 is recognisable to callers
    /// that back off on rate limiting.
    #[tokio::test]
    async fn non_2xx_statuses_are_classified() {
        for status in [404u16, 429, 503, 400] {
            let kind = successful(response(status, "nope")).await.unwrap_err();

            let classified_right = matches!(
                (status, &kind),
                (404, HsErrorKind::NotFound(_))
                    | (429, HsErrorKind::RateLimited(..))
                    | (503, HsErrorKind::ServerError(503, _))
                    | (400, HsErrorKind::Rejected(400, _))
            );
            assert!(classified_right, "HTTP {status} classified as {kind:?}");
        }
    }

    /// An oversized error body is truncated into the message, not rejected as
    /// a size violation: the size caps are for the bodies of 2xx responses.
    #[tokio::test]
    async fn error_body_is_capped() {
        let body = "x".repeat(MAX_ERROR_BODY * 4);

        let kind = successful(response(500, body)).await.unwrap_err();

        let message = kind.to_string();
        assert!(matches!(kind, HsErrorKind::ServerError(500, _)), "{kind:?}");
        assert!(message.ends_with("… (truncated)"), "{message}");
        assert!(message.len() < MAX_ERROR_BODY * 2, "{}", message.len());
    }

    /// A non-2xx response whose body cannot be read still fails on the status.
    #[tokio::test]
    async fn unreadable_error_body_still_fails_on_status() {
        let body = reqwest::Body::wrap_stream(futures::stream::iter(vec![Err::<bytes::Bytes, _>(
            std::io::Error::other("connection reset"),
        )]));

        let kind = successful(response(502, body)).await.unwrap_err();

        assert!(matches!(kind, HsErrorKind::ServerError(502, _)), "{kind:?}");
    }

    // --- read_user_events ---

    fn stream_event(cursor: u64) -> pubky::Result<pubky::Event> {
        let owner = pubky::Keypair::random().public_key();
        Ok(pubky::Event {
            event_type: pubky::EventType::Delete,
            resource: PubkyResource::new(owner, "/pub/pubky.app/profile.json").expect("valid path"),
            cursor: EventCursor::new(cursor),
        })
    }

    /// The read ends once it holds exactly `limit` events: a homeserver that then holds the
    /// connection open is neither waited for nor logged. Time is paused, so a read that
    /// waits fails at once.
    #[tokio::test(start_paused = true)]
    #[tracing_test::traced_test]
    async fn user_events_read_ends_at_the_limit_without_waiting_for_more() {
        let user = pubky::Keypair::random().public_key();
        let mut stream = futures::stream::iter([stream_event(1), stream_event(2)])
            .chain(futures::stream::pending());

        let events = tokio::time::timeout(
            Duration::from_secs(1),
            read_user_events(&mut stream, 2, &hs_id(), &user),
        )
        .await
        .expect("the read must end at the limit")
        .unwrap();

        let cursors: Vec<u64> = events.iter().map(|event| event.cursor).collect();
        assert_eq!(cursors, [1, 2]);
        assert!(!logs_contain("more than the requested limit"));
    }

    /// A full page is normal: a homeserver that sends exactly `limit` events and ends the
    /// stream is not logged.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn user_events_exactly_at_the_limit_are_not_logged() {
        let user = pubky::Keypair::random().public_key();
        let mut stream = futures::stream::iter([stream_event(1), stream_event(2)]);

        let events = read_user_events(&mut stream, 2, &hs_id(), &user)
            .await
            .unwrap();

        assert_eq!(events.len(), 2);
        assert!(!logs_contain("more than the requested limit"));
    }

    /// A homeserver that has already sent more than the `limit` asked for is logged, and
    /// only the events asked for are returned.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn user_events_past_the_limit_are_logged_and_dropped() {
        let user = pubky::Keypair::random().public_key();
        let mut stream = futures::stream::iter([stream_event(1), stream_event(2), stream_event(3)]);

        let events = read_user_events(&mut stream, 2, &hs_id(), &user)
            .await
            .unwrap();

        let cursors: Vec<u64> = events.iter().map(|event| event.cursor).collect();
        assert_eq!(cursors, [1, 2]);
        assert!(logs_contain("more than the requested limit"));
    }

    /// A failure after the response headers fails the read as a transport error, which
    /// ends the user's read.
    #[tokio::test]
    async fn user_event_stream_error_is_a_transport_failure() {
        let error = pubky::Error::from(pubky::errors::RequestError::Validation {
            message: "SSE stream error: unexpected EOF".into(),
        });
        let user = pubky::Keypair::random().public_key();
        let mut stream = futures::stream::iter([stream_event(1), Err(error)]);

        let kind = read_user_events(&mut stream, 10, &hs_id(), &user)
            .await
            .unwrap_err();

        assert!(matches!(kind, HsErrorKind::Transport(_)), "{kind:?}");
    }

    // --- user_events_with ---

    /// A 5xx, a transport failure or a 429 on the `/events-stream` request ends the user's
    /// read, unlike the same failure on a file fetch.
    #[tokio::test]
    async fn user_event_stream_failures_end_the_read() {
        for kind in [
            HsErrorKind::ServerError(530, "".into()),
            HsErrorKind::transport("connection reset"),
            HsErrorKind::RateLimited("slow down".into(), None),
        ] {
            let error = user_events_with(&hs_id(), async { Err(kind) })
                .await
                .unwrap_err();

            let error = crate::errors::EventProcessorError::from(error);
            assert!(
                matches!(
                    error,
                    crate::errors::EventProcessorError::HsEventsStreamServerError(_)
                        | crate::errors::EventProcessorError::HsEventsStreamTransportFailed(_)
                        | crate::errors::EventProcessorError::HsEventsStreamRateLimited { .. }
                ),
                "{error:?}"
            );
            assert!(error.should_not_retry_now(), "{error:?}");
        }
    }

    // --- get_resource_with / get_blob_with ---

    /// A 5xx or a transport failure fetching a resource or a blob, which any user can point
    /// at any host, stays one event's failure and does not end the read.
    #[tokio::test]
    async fn resource_and_blob_failures_stay_per_event() {
        use crate::errors::EventProcessorError;
        use nexus_common::db::PubkyClientError;

        let failures = || {
            [
                HsErrorKind::ServerError(500, "".into()),
                HsErrorKind::transport("connection refused"),
            ]
        };

        // The fetch fails before any body is read, so the blob cap plays no part.
        let unused_cap = 1024;
        let mut errors = Vec::new();
        for kind in failures() {
            errors.push(get_resource_with(&hs_id(), async { Err(kind) }).await);
        }
        for kind in failures() {
            errors.push(get_blob_with(&hs_id(), unused_cap, async { Err(kind) }).await);
        }

        for error in errors {
            let error = error.unwrap_err();
            assert_eq!(error.hs, HS_ID, "labelled with the key asked: {error:?}");
            let error = EventProcessorError::from(error);
            assert!(
                matches!(
                    &error,
                    EventProcessorError::PubkyClientError(e) if matches!(
                        e.as_ref(),
                        PubkyClientError::ServerError5xx { .. } | PubkyClientError::RequestFailed { .. }
                    )
                ),
                "{error:?}"
            );
            assert!(!error.should_not_retry_now(), "{error:?}");
        }
    }

    /// A JSON resource is read up to [`MAX_RESOURCE_SIZE`] bytes and no further.
    #[tokio::test]
    async fn resources_are_capped_at_max_resource_size() {
        use crate::errors::EventProcessorError;

        let at_cap = response(200, vec![0u8; MAX_RESOURCE_SIZE]);
        let body = get_resource_with(&hs_id(), async { Ok(at_cap) })
            .await
            .expect("a body at the cap is accepted");
        assert_eq!(body.len(), MAX_RESOURCE_SIZE);

        let over_cap = response(200, vec![0u8; MAX_RESOURCE_SIZE + 1]);
        let error = get_resource_with(&hs_id(), async { Ok(over_cap) })
            .await
            .unwrap_err();
        let error = EventProcessorError::from(error);
        assert!(
            matches!(error, EventProcessorError::FetchSizeExceeded(_, max) if max == MAX_RESOURCE_SIZE as u64),
            "{error:?}"
        );
    }

    // --- asked_of ---

    /// A failed fetch is labelled with the homeserver asked, and with the owner's key only
    /// when it was left to their record.
    #[test]
    fn a_fetch_is_labelled_with_the_homeserver_asked_or_else_the_owner() {
        let owner = pubky::Keypair::random().public_key();
        let resource = resource_of(&owner, "/pub/pubky.app/blobs/0001");

        assert_eq!(asked_of(Some(&hs_id()), &resource), hs_id());
        assert_eq!(asked_of(None, &resource).to_string(), owner.z32());
    }
}
