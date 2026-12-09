use std::fmt::Display;

use pubky::errors::RequestError;
use pubky::PublicKey;

use super::fetch::{format_error_body, MAX_ERROR_BODY};

/// Why a [`WatcherClient`](super::WatcherClient) could not be built: the Pubky SDK could
/// not build its HTTP or PKARR client. See
/// [`WatcherClientBuilder::build`](super::WatcherClientBuilder::build),
/// [`WatcherClient::mainnet`](super::WatcherClient::mainnet) and
/// [`WatcherClient::testnet`](super::WatcherClient::testnet).
///
/// The SDK's error is its [`source`](std::error::Error::source), and nowhere else, so the
/// crate's API does not depend on the SDK's error types.
#[derive(Debug, thiserror::Error)]
#[error("could not build the Pubky client")]
pub struct ClientError {
    #[source]
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl ClientError {
    /// A build that failed because of `source`, the SDK's error.
    pub(crate) fn build(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self {
            source: Box::new(source),
        }
    }
}

/// A failed Read of a Homeserver, made through [`WatcherClient`](super::WatcherClient) or
/// another implementation of the Client's Read traits.
///
/// An Indexer chooses its own Retry policy by the [`kind`](Self::kind) of the failure. To
/// back a Homeserver off, it asks [`Self::homeserver_unavailable`] first, which looks at
/// which Read failed before the `kind`, and chooses how long by the `kind` only then.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{op:?} {hs}: {kind}")]
#[non_exhaustive]
pub struct HsError {
    /// The Homeserver pubkey the Read went to, as z-base-32 text, or for
    /// [`ResourceReader::read_blob_by_record`](super::ResourceReader::read_blob_by_record), the
    /// blob's User pubkey. Not a [`PublicKey`], which also holds the decoded key and would make
    /// every error several times larger.
    pub hs: String,
    /// Which Read failed.
    pub op: HsOp,
    /// Why the Read failed.
    pub kind: HsErrorKind,
}

impl HsError {
    /// A failure of the Read `op` on `hs` ([`Self::hs`] says which key), for the reason
    /// `kind`.
    pub fn new(hs: &PublicKey, op: HsOp, kind: HsErrorKind) -> Self {
        Self {
            hs: hs.z32(),
            op,
            kind,
        }
    }

    /// Whether the Homeserver is unavailable: a Read of its Events feed or of an Event stream
    /// on it timed out ([`HsErrorKind::Timeout`]), could not reach it or read its answer
    /// ([`HsErrorKind::Transport`]), or was answered with a `5xx`
    /// ([`HsErrorKind::ServerError`]) or a `429` ([`HsErrorKind::RateLimited`]). Its next Read
    /// would likely fail the same way.
    ///
    /// `false` means only this Read failed: the Homeserver answered and refused it
    /// (`NotFound`, `Rejected`, `408` included), its answer was over the cap (`TooLarge`), or
    /// it could not be made (`Malformed`, `Sdk`). Other Reads of the Homeserver may still
    /// succeed, unless the `Malformed` comes from the Homeserver's own record (an ICANN
    /// domain that cannot be a URL's host). A failed Read of a Resource or a blob is always
    /// `false`, whatever its kind: it is one Event's failure.
    pub fn homeserver_unavailable(&self) -> bool {
        match self.op {
            HsOp::ReadResource | HsOp::ReadBlob => false,
            // No catch-all arm: a kind added later does not compile until it is sorted here.
            HsOp::ReadFeed | HsOp::ReadStream => match self.kind {
                HsErrorKind::Timeout
                | HsErrorKind::Transport(_)
                | HsErrorKind::ServerError(..)
                | HsErrorKind::RateLimited(_) => true,
                HsErrorKind::NotFound(_)
                | HsErrorKind::Rejected(..)
                | HsErrorKind::TooLarge { .. }
                | HsErrorKind::Malformed(_)
                | HsErrorKind::Sdk(_) => false,
            },
        }
    }
}

/// Which Read a Homeserver was asked for.
/// It labels every [`HsError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HsOp {
    /// A Read of a Homeserver's Events feed
    /// ([`FeedReader::read_feed`](super::FeedReader::read_feed)).
    ReadFeed,
    /// A Read of a User pubkey's Event stream
    /// ([`StreamReader::read_stream`](super::StreamReader::read_stream)).
    ReadStream,
    /// A Read of the Resource a `PUT` Event names
    /// ([`ResourceReader::read_resource`](super::ResourceReader::read_resource)).
    ReadResource,
    /// A Read of a blob ([`ResourceReader::read_blob`](super::ResourceReader::read_blob)).
    ReadBlob,
}

/// Why a Read of a Homeserver failed.
///
/// Homeserver-supplied text (response bodies, transport messages) is capped at 4 KiB when a
/// kind is built through its constructors, such as [`Self::from_status`], before it can
/// reach a log line or a span.
///
/// New kinds may come in a minor release.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum HsErrorKind {
    /// The Homeserver answered `404 Not Found`, with the start of its body.
    #[error("HTTP 404: {0}")]
    NotFound(String),
    /// The Homeserver answered `429 Too Many Requests`, with the start of its body.
    #[error("HTTP 429: {0}")]
    RateLimited(String),
    /// The Homeserver answered a `5xx` status, with the start of its body.
    #[error("HTTP {0}: {1}")]
    ServerError(u16, String),
    /// Any other non-2xx status.
    #[error("HTTP {0}: {1}")]
    Rejected(u16, String),
    /// The request, its response body included, took longer than the Client's timeout
    /// ([`DEFAULT_REQUEST_TIMEOUT`](super::DEFAULT_REQUEST_TIMEOUT) by default). A timeout
    /// inside the body of an Event stream's response is a [`HsErrorKind::Transport`].
    #[error("timed out")]
    Timeout,
    /// The Homeserver could not be reached, or its response could not be read
    /// ([`HsErrorKind::transport`]). So is whatever fails an Event stream's response after
    /// its headers, except an Event over the size cap ([`HsErrorKind::TooLarge`]).
    #[error("transport failed: {0}")]
    Transport(String),
    /// The response is larger than the cap for its kind of Read: see
    /// [`ResourceReader`](super::ResourceReader) and, for one Event of an Event stream,
    /// [`StreamReader::read_stream`](super::StreamReader::read_stream).
    #[error("{got} bytes, over the {max} byte limit")]
    TooLarge {
        /// The size the Homeserver announced, or the bytes read before stopping; one byte
        /// over the cap for an Event of an Event stream.
        /// In bytes, as the cap ([`HsErrorKind::TooLarge`]).
        got: u64,
        /// The cap the Read was under.
        /// For a blob, the Client's cap
        /// ([`DEFAULT_MAX_FILE_SIZE`](super::DEFAULT_MAX_FILE_SIZE) by default).
        max: u64,
    },
    /// The SDK refused the request, could not decode the answer, or could not find a User
    /// pubkey's Homeserver record: neither a status nor a transport failure.
    /// Built by the [`WatcherClient`](super::WatcherClient) from the SDK's error.
    #[error("sdk: {0}")]
    Sdk(String),
    /// A request that could not be built, e.g. from a malformed Homeserver URL.
    /// Built with [`HsErrorKind::malformed`].
    #[error("malformed: {0}")]
    Malformed(String),
}

impl HsErrorKind {
    /// Classifies a non-2xx status: gives [`HsErrorKind::NotFound`], [`HsErrorKind::RateLimited`],
    /// [`HsErrorKind::ServerError`] or [`HsErrorKind::Rejected`].
    pub fn from_status(status: u16, body: &[u8]) -> Self {
        let body = format_error_body(body, MAX_ERROR_BODY);
        match status {
            404 => Self::NotFound(body),
            429 => Self::RateLimited(body),
            500..=599 => Self::ServerError(status, body),
            _ => Self::Rejected(status, body),
        }
    }

    /// A failure to reach the Homeserver or to read its response ([`HsErrorKind::Transport`]).
    pub fn transport(error: impl Display) -> Self {
        Self::Transport(capped(error))
    }

    /// A request that could not be built ([`HsErrorKind::Malformed`]).
    pub fn malformed(error: impl Display) -> Self {
        Self::Malformed(capped(error))
    }

    /// A `reqwest` failure: a timeout, or else a transport failure.
    pub(crate) fn from_reqwest(error: &reqwest::Error) -> Self {
        match error.is_timeout() {
            true => Self::Timeout,
            false => Self::transport(error),
        }
    }

    /// Classifies an SDK error.
    ///
    /// A status lands by its code and a transport failure stays one. A validation, JSON
    /// decode, oversized-answer or PKARR failure is an [`HsErrorKind::Sdk`] failure. An error building the
    /// request (`Parse`, `Build`, `Authentication`) is malformed. So is a
    /// failed grant credential refresh (`CredentialRefresh`): only a signed-in client
    /// refreshes one, and the Client never signs in.
    pub(crate) fn from_sdk(error: pubky::Error) -> Self {
        match error {
            pubky::Error::Request(RequestError::Server {
                status, message, ..
            }) => Self::from_status(status.as_u16(), message.as_bytes()),
            pubky::Error::Request(RequestError::Transport(e)) => Self::from_reqwest(&e),
            pubky::Error::Request(
                RequestError::Validation { .. }
                | RequestError::DecodeJson { .. }
                | RequestError::Oversized { .. },
            )
            | pubky::Error::Pkarr(_) => Self::Sdk(capped(error)),
            pubky::Error::Parse(_)
            | pubky::Error::Authentication(_)
            | pubky::Error::CredentialRefresh(_)
            | pubky::Error::Build(_) => Self::malformed(error),
        }
    }
}

/// `error`'s message, cut to [`MAX_ERROR_BODY`] bytes.
fn capped(error: impl Display) -> String {
    format_error_body(error.to_string().as_bytes(), MAX_ERROR_BODY)
}

/// A failing body read gives a non-timeout `reqwest::Error`, as an unreachable Homeserver
/// or a reset connection does.
#[cfg(test)]
pub(crate) async fn transport_error() -> reqwest::Error {
    let body = reqwest::Body::wrap_stream(futures::stream::iter(vec![Err::<bytes::Bytes, _>(
        std::io::Error::other("connection reset"),
    )]));
    reqwest::Response::from(http::Response::new(body))
        .bytes()
        .await
        .unwrap_err()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pubky::errors::{AuthError, BuildError, PkarrError};
    use pubky::CredentialRefreshError;
    use reqwest::StatusCode;
    use std::error::Error;

    /// A failed client build says what failed, and gives the SDK's error only as its source,
    /// so a printer of the error chain shows each message once.
    #[test]
    fn a_client_build_failure_gives_the_sdk_error_only_as_its_source() {
        let error = ClientError::build(std::io::Error::other("no TLS roots"));

        assert_eq!(error.to_string(), "could not build the Pubky client");
        assert_eq!(
            error.source().map(ToString::to_string).as_deref(),
            Some("no TLS roots")
        );
    }

    /// A `reqwest::Error` that `is_timeout()`: a request to a local socket nothing answers
    /// on, with a timeout shorter than its patience.
    async fn timeout_error() -> reqwest::Error {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(50))
            .no_proxy()
            .build()
            .unwrap();
        let error = client.get(url).send().await.unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
        error
    }

    /// SDK errors are classified so that statuses land by their code, validation failures
    /// are SDK failures, and errors building the request are malformed.
    #[test]
    fn sdk_errors_are_classified() {
        let server = |status: u16| {
            HsErrorKind::from_sdk(pubky::Error::from(RequestError::Server {
                status: StatusCode::from_u16(status).unwrap(),
                message: "nope".into(),
                retry_after: None,
            }))
        };
        assert!(matches!(server(404), HsErrorKind::NotFound(_)));
        assert!(matches!(server(429), HsErrorKind::RateLimited(_)));
        assert!(matches!(server(503), HsErrorKind::ServerError(503, _)));
        assert!(matches!(server(400), HsErrorKind::Rejected(400, _)));

        let validation = HsErrorKind::from_sdk(pubky::Error::from(RequestError::Validation {
            message: "Cannot subscribe to more than 50 users".into(),
        }));
        assert!(matches!(validation, HsErrorKind::Sdk(_)), "{validation:?}");
        let decode = HsErrorKind::from_sdk(pubky::Error::from(RequestError::DecodeJson {
            message: "expected value at line 1".into(),
        }));
        assert!(matches!(decode, HsErrorKind::Sdk(_)), "{decode:?}");
        let pkarr = HsErrorKind::from_sdk(pubky::Error::from(PkarrError::InvalidRecord(
            "no homeserver record".into(),
        )));
        assert!(matches!(pkarr, HsErrorKind::Sdk(_)), "{pkarr:?}");

        let parse_error = reqwest::Url::parse("https://").unwrap_err();
        let parse = HsErrorKind::from_sdk(pubky::Error::from(parse_error));
        assert!(matches!(parse, HsErrorKind::Malformed(_)), "{parse:?}");
        let auth = HsErrorKind::from_sdk(pubky::Error::from(AuthError::Validation(
            "missing token".into(),
        )));
        assert!(matches!(auth, HsErrorKind::Malformed(_)), "{auth:?}");
        let refresh = HsErrorKind::from_sdk(pubky::Error::from(CredentialRefreshError::Request {
            status: None,
        }));
        assert!(matches!(refresh, HsErrorKind::Malformed(_)), "{refresh:?}");
        let build = HsErrorKind::from_sdk(pubky::Error::from(BuildError::EmptyRootCertificates));
        assert!(matches!(build, HsErrorKind::Malformed(_)), "{build:?}");
    }

    /// A failed Read of an Events feed or an Event stream says the Homeserver is unavailable
    /// when it timed out, could not reach it, or got a `5xx` or a `429`, and not when the
    /// Homeserver refused it. A failed Read of a Resource or a blob never says so.
    #[test]
    fn a_failed_read_says_whether_the_homeserver_is_unavailable() {
        let key = pubky::Keypair::random().public_key();
        let refused_kinds = [
            HsErrorKind::NotFound(String::new()),
            HsErrorKind::Rejected(400, String::new()),
            HsErrorKind::Rejected(408, String::new()),
            HsErrorKind::TooLarge { got: 2, max: 1 },
            HsErrorKind::Malformed(String::new()),
            HsErrorKind::Sdk(String::new()),
        ];
        let unavailable_kinds = [
            HsErrorKind::Timeout,
            HsErrorKind::Transport(String::new()),
            HsErrorKind::ServerError(503, String::new()),
            HsErrorKind::RateLimited(String::new()),
        ];
        let unavailable =
            |op, kind: &HsErrorKind| HsError::new(&key, op, kind.clone()).homeserver_unavailable();

        for op in [HsOp::ReadFeed, HsOp::ReadStream] {
            for kind in &refused_kinds {
                assert!(!unavailable(op, kind), "{op:?} {kind:?}");
            }
            for kind in &unavailable_kinds {
                assert!(unavailable(op, kind), "{op:?} {kind:?}");
            }
        }
        for op in [HsOp::ReadResource, HsOp::ReadBlob] {
            for kind in refused_kinds.iter().chain(&unavailable_kinds) {
                assert!(!unavailable(op, kind), "{op:?} {kind:?}");
            }
        }
    }

    #[test]
    fn statuses_are_classified() {
        let kind = |status: u16| HsErrorKind::from_status(status, b"");
        assert!(matches!(kind(404), HsErrorKind::NotFound(_)));
        assert!(matches!(kind(429), HsErrorKind::RateLimited(_)));
        assert!(matches!(kind(503), HsErrorKind::ServerError(503, _)));
        assert!(matches!(kind(400), HsErrorKind::Rejected(400, _)));
        assert!(matches!(kind(302), HsErrorKind::Rejected(302, _)));
    }

    /// Homeserver text is capped when the kind is built, so a huge body or message
    /// never reaches a log line.
    #[test]
    fn homeserver_text_is_capped() {
        let huge = "x".repeat(MAX_ERROR_BODY * 4);

        let status = HsErrorKind::from_status(502, huge.as_bytes());
        let sdk_status = HsErrorKind::from_sdk(pubky::Error::from(RequestError::Server {
            status: StatusCode::BAD_GATEWAY,
            message: huge.clone(),
            retry_after: None,
        }));
        let sdk = HsErrorKind::from_sdk(pubky::Error::from(RequestError::Validation {
            message: huge.clone(),
        }));
        let transport = HsErrorKind::transport(&huge);
        let malformed = HsErrorKind::malformed(&huge);

        for kind in [status, sdk_status, sdk, transport, malformed] {
            let message = kind.to_string();
            assert!(message.ends_with("… (truncated)"), "{message}");
            assert!(message.len() < MAX_ERROR_BODY + 64, "{}", message.len());
        }
    }

    /// A request that timed out is its own kind, so a log tells it from a reset connection.
    #[tokio::test]
    async fn timed_out_requests_are_classified_as_timeouts() {
        let kind = HsErrorKind::from_sdk(pubky::Error::from(RequestError::Transport(
            timeout_error().await,
        )));

        assert!(matches!(kind, HsErrorKind::Timeout), "{kind:?}");
    }

    /// A failure to reach the Homeserver or read its answer is a transport failure.
    #[tokio::test]
    async fn transport_failures_are_classified() {
        let error = pubky::Error::from(RequestError::Transport(transport_error().await));
        let kind = HsErrorKind::from_sdk(error);
        assert!(matches!(kind, HsErrorKind::Transport(_)), "{kind:?}");
    }
}
