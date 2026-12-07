//! How the watcher classifies the homeserver client's failures (`EventProcessorError::from(HsError)`):
//! these checks came with the client from `nexus-watcher/src/homeserver/` when it moved to
//! `nexus-hs-reader`, which labels each failure and leaves deciding what it stops to the watcher.

use nexus_common::db::PubkyClientError;
use nexus_hs_reader::homeserver::MAX_RESOURCE_SIZE;
use pubky::errors::{AuthError, BuildError, PkarrError, RequestError};
use pubky::StatusCode;
use pubky_social_specs::PubkyId;

use super::{HsError, HsErrorKind, HsOp};
use crate::errors::EventProcessorError;
use crate::events::retry::RetryScheduler;

const HS_ID: &str = "1hb71xx9km3f4pw5izsy1gn19ff1uuuqonw4mcygzobwkryujoiy";

fn hs_id() -> PubkyId {
    PubkyId::try_from(HS_ID).expect("valid test Pubky ID")
}

/// A failing body read gives a non-timeout `reqwest::Error`, as an unreachable homeserver
/// or a reset connection does.
async fn transport_error() -> reqwest::Error {
    let body = reqwest::Body::wrap_stream(futures::stream::iter(vec![Err::<bytes::Bytes, _>(
        std::io::Error::other("connection reset"),
    )]));
    reqwest::Response::from(http::Response::new(body))
        .bytes()
        .await
        .unwrap_err()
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

/// An SDK validation failure on a fetch is retried like a failed request; an error building
/// the request is never retried, and does not stop the run.
#[test]
fn sdk_failures_on_a_fetch_are_retried_unless_the_request_cannot_be_built() {
    let validation = HsErrorKind::from_sdk(pubky::Error::from(RequestError::Validation {
        message: "Cannot subscribe to more than 50 users".into(),
    }));
    let parse = HsErrorKind::from_sdk(pubky::Error::from(
        reqwest::Url::parse("https://").unwrap_err(),
    ));
    let retried: EventProcessorError = HsError::new(&hs_id(), HsOp::GetResource, validation).into();
    let dropped: EventProcessorError = HsError::new(&hs_id(), HsOp::GetResource, parse).into();
    assert!(RetryScheduler::should_enqueue_related_event(&retried));
    assert!(!RetryScheduler::should_enqueue_related_event(&dropped));
    assert!(!dropped.should_not_retry_now());
}

/// A 5xx or a transport failure on the `/events-stream` request stops the homeserver's
/// run, unlike the same failure on a file fetch.
#[test]
fn user_event_stream_failures_stop_the_run() {
    for kind in [
        HsErrorKind::ServerError(530, "".into()),
        HsErrorKind::transport("connection reset"),
    ] {
        let error = EventProcessorError::from(HsError::new(&hs_id(), HsOp::UserEvents, kind));
        assert!(
            matches!(
                error,
                EventProcessorError::HsEventsStreamServerError(_)
                    | EventProcessorError::HsEventsStreamTransportFailed(_)
            ),
            "{error:?}"
        );
        assert!(error.should_not_retry_now(), "{error:?}");
    }
}

/// Only a 429 that outlasts the client's retries reaches the watcher, and it stops the
/// homeserver's run.
#[test]
fn a_rate_limit_outlasting_the_retries_stops_the_run() {
    let error = EventProcessorError::from(HsError::new(
        &hs_id(),
        HsOp::UserEvents,
        HsErrorKind::RateLimited("slow down".into()),
    ));
    assert!(
        matches!(error, EventProcessorError::HsEventsStreamRateLimitExhausted),
        "{error:?}"
    );
    assert!(error.should_not_retry_now());
}

/// A 5xx or a transport failure fetching a resource or a blob, which any user can point
/// at any host, stays one event's failure and does not stop the run.
#[test]
fn resource_and_blob_failures_stay_per_event() {
    for op in [HsOp::GetResource, HsOp::GetBlob] {
        for kind in [
            HsErrorKind::ServerError(500, "".into()),
            HsErrorKind::transport("connection refused"),
        ] {
            let error = EventProcessorError::from(HsError::new(&hs_id(), op, kind));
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
}

/// A resource over [`MAX_RESOURCE_SIZE`] is a size violation.
#[test]
fn an_oversized_resource_exceeds_the_fetch_size() {
    let error = EventProcessorError::from(HsError::new(
        &hs_id(),
        HsOp::GetResource,
        HsErrorKind::TooLarge {
            got: MAX_RESOURCE_SIZE as u64 + 1,
            max: MAX_RESOURCE_SIZE as u64,
        },
    ));
    assert!(
        matches!(error, EventProcessorError::FetchSizeExceeded(_, max) if max == MAX_RESOURCE_SIZE as u64),
        "{error:?}"
    );
}

/// On a fetch, the client's classification and `PubkyClientError::from` decide the same
/// for every SDK error, a build error and a timed-out request included: whether the run
/// stops, whether the event is retried, and whether it was a 404. The compiler cannot
/// check the two lists against each other, so this does.
#[tokio::test]
async fn sdk_classification_agrees_with_the_shared_converter() {
    let server = |status: u16| {
        pubky::Error::from(RequestError::Server {
            status: StatusCode::from_u16(status).unwrap(),
            message: "nope".into(),
            retry_after: None,
        })
    };
    // Two of each, the SDK's error not being `Clone`.
    let pair = |make: &dyn Fn() -> pubky::Error| (make(), make());
    let mut pairs = vec![
        pair(&|| server(404)),
        pair(&|| server(429)),
        pair(&|| server(503)),
        pair(&|| server(400)),
        pair(&|| server(403)),
        pair(&|| server(408)),
        pair(&|| {
            pubky::Error::from(RequestError::Validation {
                message: "bad".into(),
            })
        }),
        pair(&|| {
            pubky::Error::from(RequestError::DecodeJson {
                message: "bad".into(),
            })
        }),
        pair(&|| {
            pubky::Error::from(RequestError::Oversized {
                limit: 1,
                label: "body".into(),
            })
        }),
        pair(&|| pubky::Error::from(PkarrError::InvalidRecord("bad".into()))),
        pair(&|| pubky::Error::from(reqwest::Url::parse("https://").unwrap_err())),
        pair(&|| pubky::Error::from(AuthError::Validation("bad".into()))),
    ];
    pairs.push((
        pubky::Error::from(RequestError::Transport(transport_error().await)),
        pubky::Error::from(RequestError::Transport(transport_error().await)),
    ));
    pairs.push((
        pubky::Error::from(RequestError::Transport(timeout_error().await)),
        pubky::Error::from(RequestError::Transport(timeout_error().await)),
    ));
    pairs.push((
        pubky::Error::from(BuildError::Http(transport_error().await)),
        pubky::Error::from(BuildError::Http(transport_error().await)),
    ));

    let hs = PubkyId::try_from("1hb71xx9km3f4pw5izsy1gn19ff1uuuqonw4mcygzobwkryujoiy").unwrap();
    for (via_client, via_converter) in pairs {
        let label = via_converter.to_string();
        let via_client: EventProcessorError =
            HsError::new(&hs, HsOp::GetResource, HsErrorKind::from_sdk(via_client)).into();
        let via_converter = EventProcessorError::from(PubkyClientError::from(via_converter));

        assert_eq!(
            via_client.should_not_retry_now(),
            via_converter.should_not_retry_now(),
            "{label}"
        );
        assert_eq!(
            RetryScheduler::should_enqueue_related_event(&via_client),
            RetryScheduler::should_enqueue_related_event(&via_converter),
            "{label}"
        );
        assert_eq!(
            via_client.is_not_found(),
            via_converter.is_not_found(),
            "{label}"
        );
    }
}

/// A transport failure stops the run on the event stream, and is retried on a fetch.
#[tokio::test]
async fn transport_failures_stop_the_stream_and_retry_fetches() {
    let error = pubky::Error::from(RequestError::Transport(transport_error().await));
    let kind = HsErrorKind::from_sdk(error);
    assert!(matches!(kind, HsErrorKind::Transport(_)), "{kind:?}");

    let hs = PubkyId::try_from("1hb71xx9km3f4pw5izsy1gn19ff1uuuqonw4mcygzobwkryujoiy").unwrap();
    let on_stream: EventProcessorError = HsError::new(&hs, HsOp::UserEvents, kind.clone()).into();
    assert!(on_stream.should_not_retry_now(), "{on_stream:?}");

    let on_blob: EventProcessorError = HsError::new(&hs, HsOp::GetBlob, kind).into();
    assert!(!on_blob.should_not_retry_now(), "{on_blob:?}");
    assert!(RetryScheduler::should_enqueue_related_event(&on_blob));
}
