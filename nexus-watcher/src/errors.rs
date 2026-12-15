use std::fmt::Display;
use std::sync::Arc;
use std::time::Duration;

use nexus_common::db::kv::RedisError;
use nexus_common::db::{GraphError, PubkyClientError};
use nexus_common::models::error::ModelError;
use thiserror::Error;

use crate::homeserver::{HsError, HsErrorKind, HsOp};

#[derive(Error, Debug, Clone)]
pub enum EventProcessorError {
    /// Failed to execute query in the graph database
    #[error("GraphQueryFailed (should_not_retry_now: {0}): {1}")]
    GraphQueryFailed(bool, String),

    /// The event could not be indexed due to missing graph dependencies
    #[error("MissingDependency: Could not be indexed")]
    MissingDependency { dependency: Vec<String> },

    /// Failed to complete indexing due to a Redis operation error
    #[error("IndexOperationFailed (should_not_retry_now: {0}): Indexing incomplete due to Redis error: {1}")]
    IndexOperationFailed(bool, String),

    /// The event appears to be unindexed. Verify the event in the retry queue
    #[error("SkipIndexing: The PUT event appears to be unindexed, so we cannot delete an object that doesn't exist")]
    SkipIndexing,

    /// The event could not be parsed from a line
    #[error("InvalidEventLine: {0}")]
    InvalidEventLine(String),

    #[error("HS returned an event for different user than expected: hs_id={hs_id}, expected={expected_user_id}, received={event_user_id}")]
    UserIdMismatch {
        hs_id: String,
        expected_user_id: String,
        event_user_id: String,
    },

    /// A homeserver returned a per-user event cursor at or below the cursor
    /// floor: the user's stored cursor, or an earlier event in the same batch.
    #[error("HS returned an out-of-order event cursor: hs_id={hs_id}, user_id={user_id}, cursor={cursor}, cursor_floor={cursor_floor}")]
    EventCursorOutOfOrder {
        hs_id: String,
        user_id: String,
        cursor: u64,
        cursor_floor: u64,
    },

    /// The event payload deserialized but failed `pubky-social-specs` v0 validation
    /// (e.g. unknown post kind, malformed Collection envelope, oversized field).
    /// Non-retryable: re-running the same payload will produce the same error.
    #[error("SpecValidation: {0}")]
    SpecValidation(String),

    /// A scan could not advance (a stalled keyset scan, a tags page whose write changed
    /// nothing), or stored data lacks what the handler needs (a tagged Resource with no `uri`):
    /// a deterministic data anomaly, so retrying reproduces it and the event is dropped. Inside
    /// a flip step it is wrapped in [`Self::FlipFailed`] instead, which keeps the user at `v0`
    /// and retries the step whole.
    #[error("DataAnomaly: {0}")]
    DataAnomaly(String),

    /// A step of the flip failed, between the gate's `Flip` decision and the epoch write: the
    /// internal migration or the epoch write after it.
    /// `step` names the step and `source` keeps the cause, so one line shows what failed and why.
    ///
    /// Its retry class is its own, whatever the source's, so a new migration step cannot pick
    /// one by accident: always enqueued, never a batch stop, the transient backoff and
    /// `max_retries`, and no limit while the user is still `v0` in the graph
    /// (`RetryProcessor::limit_reached`). Losing a flip would strand its user at `v0`, so a
    /// Neo4j or Redis outage of any length delays it instead; a bug in a migration query pins
    /// the affected flips hourly, in the queue and the logs, until a release fixes it. Never a
    /// batch stop, so the user's next events are handled while they are still `v0`: the gate
    /// holds their `pubky.app` DELs and `social/v1` writes until the flip lands (`Gate::Defer`),
    /// each for the dependency limit.
    #[error("FlipFailed at step `{step}`: {source}")]
    FlipFailed {
        step: &'static str,
        source: Box<EventProcessorError>,
    },

    /// The event is valid but targets a resource kind this handler does not index (e.g. a tag on
    /// something that is neither a Post nor a User, or a bookmark of something that is not a
    /// Post). Non-retryable: the target kind will not change.
    #[error("UnsupportedTarget: {0}")]
    UnsupportedTarget(String),

    /// An edit names a different reply parent or repost embed than the post holds. Both are set
    /// when the post is created, so the edit is rejected whole. Non-retryable: the same payload
    /// is rejected again.
    #[error("PostParentChanged: {0}")]
    PostParentChanged(String),

    /// Fetch exceeded size cap (non-retryable).
    #[error("FetchSizeExceeded: {0} bytes (limit: {1} bytes)")]
    FetchSizeExceeded(u64, u64),

    /// The Pubky client could not resolve the pubky
    #[error("PubkyClientError: {0}")]
    PubkyClientError(Arc<PubkyClientError>),

    /// A homeserver's /events-stream answered 429 Too Many Requests. `retry_after` is the
    /// wait its `Retry-After` header asked for, if it had one.
    #[error("HS /events-stream rate limited (429)")]
    HsEventsStreamRateLimited { retry_after: Option<Duration> },

    /// Transport to a homeserver's /events-stream failed.
    #[error("HsEventsStreamTransportFailed: {0}")]
    HsEventsStreamTransportFailed(String),
    /// A homeserver's /events-stream answered with a 5xx.
    #[error("HsEventsStreamServerError: {0}")]
    HsEventsStreamServerError(String),

    /// The HS is blacklisted and must not be indexed.
    #[error("HsBlacklisted: {hs_id}")]
    HsBlacklisted { hs_id: String },

    /// A homeserver request that could not be built ([`HsErrorKind::Malformed`]). Not
    /// retried: a fetch's event is dropped, and an event-stream request fails its user's
    /// read, cursor kept, so the user's task backs off.
    #[error("{0}")]
    Homeserver(HsError),

    #[error("Internal error: {0}")]
    InternalError(String),

    #[error("StaticSaveFailed: {0}")]
    StaticSaveFailed(String),

    /// The flip's copy of a user's files could not check for, write or remove a `social/v1`
    /// copy: a full disk, permissions. A legacy `main` that cannot be read is not this error:
    /// the copy skips it like a missing one. It only ever leaves the copy step wrapped in
    /// [`Self::FlipFailed`], so its retry class is the flip's: enqueued, never a batch stop, and
    /// no limit while the user is `v0`. So a full disk can never dead-letter a flip, nor can one
    /// bad folder stall the user's reads: the retry runs the whole flip again, and the copy
    /// skips what already exists. A file PUT's
    /// own failed write stays the counted [`Self::StaticSaveFailed`]: there the cost of giving
    /// up is one file, here it is a user stuck at `v0`.
    #[error("MigrationDiskFailed: {0}")]
    MigrationDiskFailed(String),

    /// A guarded graph write found the graph changed under it ([`ModelError::StaleWrite`]):
    /// nothing was written. Retried, per event: the retry reads the graph again.
    #[error("StaleWrite: {0}")]
    StaleWrite(String),

    /// Catch-all for miscellaneous errors in the processor layer
    #[error("Generic error: {0}")]
    Generic(String),
}

impl From<ModelError> for EventProcessorError {
    fn from(e: ModelError) -> Self {
        match e {
            ModelError::GraphOperationFailed(source) => source.into(),
            ModelError::KvOperationFailed(source) => {
                let should_not_retry_now = source.should_not_retry_now();
                EventProcessorError::IndexOperationFailed(should_not_retry_now, source.to_string())
            }
            ModelError::HsBlacklisted { hs_id } => EventProcessorError::HsBlacklisted { hs_id },
            ModelError::InvalidInput(message) => EventProcessorError::SpecValidation(message),
            ModelError::StaleWrite(message) => EventProcessorError::StaleWrite(message),
            ModelError::UnreadableOutbox(message) => EventProcessorError::DataAnomaly(message),
            ModelError::Generic(message) => EventProcessorError::Generic(message),
        }
    }
}

impl From<PubkyClientError> for EventProcessorError {
    fn from(e: PubkyClientError) -> Self {
        EventProcessorError::PubkyClientError(Arc::new(e))
    }
}

impl From<pubky::Error> for EventProcessorError {
    fn from(e: pubky::Error) -> Self {
        PubkyClientError::from(e).into()
    }
}

/// Maps a homeserver call's failure onto the variants the processors classify.
///
/// The `/events-stream` request is the homeserver itself, so a 5xx, a transport
/// failure or a 429 there fails the whole read. On any other request
/// (a file a user can point at any host) they stay per-event.
impl From<HsError> for EventProcessorError {
    fn from(error: HsError) -> Self {
        let on_stream = error.op == HsOp::UserEvents;
        let message = error.to_string();
        match error.kind {
            HsErrorKind::TooLarge { got, max } => Self::FetchSizeExceeded(got, max),
            HsErrorKind::RateLimited(_, retry_after) if on_stream => {
                Self::HsEventsStreamRateLimited { retry_after }
            }
            HsErrorKind::ServerError(..) if on_stream => Self::HsEventsStreamServerError(message),
            HsErrorKind::Transport(_) | HsErrorKind::Timeout if on_stream => {
                Self::HsEventsStreamTransportFailed(message)
            }
            HsErrorKind::NotFound(_) => PubkyClientError::NotFound404 { message }.into(),
            HsErrorKind::RateLimited(..) => PubkyClientError::TooManyRequests429 { message }.into(),
            HsErrorKind::ServerError(..) => PubkyClientError::ServerError5xx { message }.into(),
            // 408 is a timeout, retried like one.
            HsErrorKind::Rejected(status, _) if (400..500).contains(&status) && status != 408 => {
                PubkyClientError::RequestRejected { status, message }.into()
            }
            HsErrorKind::Rejected(..)
            | HsErrorKind::Transport(_)
            | HsErrorKind::Timeout
            | HsErrorKind::Sdk(_) => PubkyClientError::RequestFailed { message }.into(),
            HsErrorKind::Malformed(_) => Self::Homeserver(error),
        }
    }
}

impl From<std::io::Error> for EventProcessorError {
    fn from(e: std::io::Error) -> Self {
        EventProcessorError::InternalError(e.to_string())
    }
}

impl From<RedisError> for EventProcessorError {
    fn from(e: RedisError) -> Self {
        EventProcessorError::IndexOperationFailed(e.should_not_retry_now(), e.to_string())
    }
}

impl From<GraphError> for EventProcessorError {
    fn from(e: GraphError) -> Self {
        match e {
            GraphError::KeysetScanStalled { .. } => EventProcessorError::DataAnomaly(e.to_string()),
            _ => EventProcessorError::GraphQueryFailed(e.should_not_retry_now(), e.to_string()),
        }
    }
}

impl EventProcessorError {
    pub fn missing_dependencies(dependency_uris: Vec<String>) -> Self {
        Self::MissingDependency {
            dependency: dependency_uris,
        }
    }

    pub fn client_error_404(message: String) -> Self {
        PubkyClientError::NotFound404 { message }.into()
    }

    pub fn static_save_failed(source: impl Display) -> Self {
        Self::StaticSaveFailed(source.to_string())
    }

    pub fn migration_disk_failed(source: impl Display) -> Self {
        Self::MigrationDiskFailed(source.to_string())
    }

    pub fn generic(source: impl Display) -> Self {
        Self::Generic(source.to_string())
    }

    pub fn internal_error(source: impl Display) -> Self {
        Self::InternalError(source.to_string())
    }

    /// Returns whether processing should stop and this error should be propagated
    /// to the caller instead of being handled as an isolated event.
    ///
    /// This method does not schedule a retry or backoff itself. Callers decide the
    /// consequence:
    ///
    /// - A user's task ends its read there, and reads the user again after a backoff, or
    ///   after the wait a rate-limited stream's `Retry-After` asked for ([`Self::is_ours`]
    ///   and [`Self::retry_after`] pick how long).
    /// - The retry processor reschedules the event without consuming its retry
    ///   allowance, then stops its current batch.
    ///
    /// `false` does not necessarily mean the error will be retried; the caller may
    /// skip it, enqueue it, or continue processing.
    pub fn should_not_retry_now(&self) -> bool {
        matches!(
            self,
            Self::GraphQueryFailed(true, _)
                | Self::IndexOperationFailed(true, _)
                | Self::HsEventsStreamRateLimited { .. }
                | Self::HsEventsStreamTransportFailed(_)
                // Only the /events-stream request maps a 5xx to this variant. A 5xx
                // on any other fetch (a file a user can point at any host) stays a
                // per-event error, or one such file would stall the whole read.
                | Self::HsEventsStreamServerError(_)

                // The external HS either has a temporary glitch or is malicious.
                // Including it here to end the read and back the user's task off.
                | Self::EventCursorOutOfOrder { .. }
        )
    }

    /// Whether a failed read of a user's events failed on our side, not on the homeserver's:
    /// the graph or Redis failed, or a content fetch was rate limited. Such a read is tried
    /// again soon; any other failure is the homeserver's or the user's, and backs the user's
    /// task off for longer.
    pub fn is_ours(&self) -> bool {
        matches!(
            self,
            Self::GraphQueryFailed(..) | Self::IndexOperationFailed(..)
        ) || self.is_rate_limited_fetch()
    }

    /// The wait a homeserver asked for when it rate limited a user's event stream: its 429's
    /// `Retry-After`. `None` for any other failure, and for a 429 that named no wait.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::HsEventsStreamRateLimited { retry_after } => *retry_after,
            _ => None,
        }
    }

    /// Whether a fetch of an event's content, not of the event stream, answered 429.
    pub fn is_rate_limited_fetch(&self) -> bool {
        matches!(
            self,
            Self::PubkyClientError(e) if matches!(e.as_ref(), PubkyClientError::TooManyRequests429 { .. })
        )
    }

    /// Returns whether this error is a 404 from the Pubky client.
    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::PubkyClientError(e) if matches!(e.as_ref(), PubkyClientError::NotFound404 { .. })
        )
    }

    pub fn is_missing_dependency(&self) -> bool {
        matches!(self, Self::MissingDependency { .. })
    }

    /// Whether a step of the flip failed ([`Self::FlipFailed`]): the one error a flip is
    /// retried without limit for. The flip step runs before the profile fetch, so a fetch error
    /// on a `social/v1` profile PUT is a `v1` user's and keeps the limit.
    pub fn is_flip_failed(&self) -> bool {
        matches!(self, Self::FlipFailed { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::retry::RetryScheduler;
    use pubky::errors::PkarrError;
    use pubky::CredentialRefreshError;

    #[test]
    fn event_stream_5xx_is_not_retry_now() {
        let err = EventProcessorError::HsEventsStreamServerError("status 530".to_string());
        assert!(
            err.should_not_retry_now(),
            "an /events-stream 5xx must end the read so the user's task backs off"
        );
    }

    #[test]
    fn client_5xx_stays_per_event() {
        let err = EventProcessorError::from(PubkyClientError::ServerError5xx {
            message: "File request failed with status 500".to_string(),
        });
        assert!(
            !err.should_not_retry_now(),
            "a 5xx outside the event stream is per-event and must not end the read"
        );
    }

    /// A failed grant credential refresh comes only from a signed-in client, which Nexus
    /// is not in production: never retried, and no read ends on it.
    #[test]
    fn credential_refresh_failure_is_not_retried() {
        let err = EventProcessorError::from(pubky::Error::from(CredentialRefreshError::Request {
            status: None,
        }));
        assert!(
            !RetryScheduler::should_enqueue_related_event(&err),
            "{err:?}"
        );
        assert!(!err.should_not_retry_now(), "{err:?}");
    }

    fn hs_error(op: HsOp, kind: HsErrorKind) -> EventProcessorError {
        let hs = pubky_social_specs::PubkyId::try_from(
            "1hb71xx9km3f4pw5izsy1gn19ff1uuuqonw4mcygzobwkryujoiy",
        )
        .unwrap();
        HsError::new(&hs, op, kind).into()
    }

    /// The wait a rate-limited event stream asked for reaches the read's error. No other
    /// failure names one: not a rate limit without the header, not a rate-limited content
    /// fetch, whose wait is not the homeserver's to set for the user's whole read.
    #[test]
    fn the_wait_a_rate_limited_event_stream_asked_for_is_kept() {
        let asked = Some(Duration::from_secs(7));
        let rate_limited =
            |op, retry_after| hs_error(op, HsErrorKind::RateLimited("".into(), retry_after));

        assert_eq!(rate_limited(HsOp::UserEvents, asked).retry_after(), asked);
        assert_eq!(rate_limited(HsOp::UserEvents, None).retry_after(), None);
        assert_eq!(rate_limited(HsOp::GetResource, asked).retry_after(), None);
        let server_error = hs_error(HsOp::UserEvents, HsErrorKind::ServerError(503, "".into()));
        assert_eq!(server_error.retry_after(), None);
    }

    /// On the event stream, a 5xx, a transport failure or a 429 fail the
    /// read, so the user's task backs off.
    #[test]
    fn event_stream_failures_end_the_read() {
        let server_error = hs_error(HsOp::UserEvents, HsErrorKind::ServerError(530, "".into()));
        let transport = hs_error(
            HsOp::UserEvents,
            HsErrorKind::transport("connection refused"),
        );
        let timeout = hs_error(HsOp::UserEvents, HsErrorKind::Timeout);
        let rate_limited = hs_error(HsOp::UserEvents, HsErrorKind::RateLimited("".into(), None));

        assert!(matches!(
            server_error,
            EventProcessorError::HsEventsStreamServerError(_)
        ));
        assert!(matches!(
            transport,
            EventProcessorError::HsEventsStreamTransportFailed(_)
        ));
        assert!(matches!(
            timeout,
            EventProcessorError::HsEventsStreamTransportFailed(_)
        ));
        assert!(matches!(
            rate_limited,
            EventProcessorError::HsEventsStreamRateLimited { retry_after: None }
        ));
        for err in [server_error, transport, timeout, rate_limited] {
            assert!(err.should_not_retry_now(), "{err}");
        }
    }

    /// The same failures on a resource or blob fetch stay per-event, and a 404 or an SDK
    /// failure on the event stream stays per-user.
    #[test]
    fn other_failures_stay_per_event() {
        for (op, kind) in [
            (HsOp::GetResource, HsErrorKind::ServerError(500, "".into())),
            (HsOp::GetBlob, HsErrorKind::transport("connection refused")),
            (HsOp::GetBlob, HsErrorKind::RateLimited("".into(), None)),
            (HsOp::UserEvents, HsErrorKind::NotFound("".into())),
            (
                HsOp::UserEvents,
                HsErrorKind::Sdk("could not resolve".into()),
            ),
        ] {
            let err = hs_error(op, kind);
            assert!(!err.should_not_retry_now(), "{err}");
            assert!(RetryScheduler::should_enqueue_related_event(&err) || err.is_not_found());
        }

        let server_error = hs_error(HsOp::GetResource, HsErrorKind::ServerError(500, "".into()));
        assert!(
            matches!(&server_error, EventProcessorError::PubkyClientError(e) if matches!(e.as_ref(), PubkyClientError::ServerError5xx { .. })),
            "{server_error:?}"
        );
        let rate_limited = hs_error(HsOp::GetBlob, HsErrorKind::RateLimited("".into(), None));
        assert!(
            matches!(&rate_limited, EventProcessorError::PubkyClientError(e) if matches!(e.as_ref(), PubkyClientError::TooManyRequests429 { .. })),
            "{rate_limited:?}"
        );
        assert!(hs_error(HsOp::UserEvents, HsErrorKind::NotFound("".into())).is_not_found());
    }

    /// A malformed event-stream request fails that user's read: nothing is enqueued, and the
    /// user's task asks again after its backoff, from the cursor it kept.
    #[test]
    fn malformed_stream_request_fails_one_users_read() {
        let err = hs_error(HsOp::UserEvents, HsErrorKind::malformed("bad url"));

        assert!(matches!(err, EventProcessorError::Homeserver(_)), "{err:?}");
        assert!(!err.should_not_retry_now());
        assert!(!RetryScheduler::should_enqueue_related_event(&err));
    }

    /// A 408, a 3xx, or a timeout off the event stream is a retried `RequestFailed`,
    /// not a permanent failure.
    #[test]
    fn timed_out_and_redirected_fetches_are_retried() {
        for (op, kind) in [
            (HsOp::GetResource, HsErrorKind::Rejected(408, "".into())),
            (HsOp::GetResource, HsErrorKind::Rejected(302, "".into())),
            (HsOp::GetBlob, HsErrorKind::Timeout),
        ] {
            let err = hs_error(op, kind);
            assert!(
                matches!(&err, EventProcessorError::PubkyClientError(e) if matches!(e.as_ref(), PubkyClientError::RequestFailed { .. })),
                "{err:?}"
            );
            assert!(
                RetryScheduler::should_enqueue_related_event(&err),
                "{err:?}"
            );
            assert!(!err.should_not_retry_now(), "{err:?}");
        }
    }

    /// Any other 4xx is the server refusing the request: never retried. A fetch drops its
    /// event, and the event stream fails its user's read, whose task backs off (#1202).
    #[test]
    fn rejected_fetches_are_not_retried() {
        for op in [HsOp::GetResource, HsOp::GetBlob, HsOp::UserEvents] {
            for status in [400, 401, 403, 410] {
                let err = hs_error(op, HsErrorKind::Rejected(status, "".into()));
                assert!(
                    matches!(&err, EventProcessorError::PubkyClientError(e) if matches!(e.as_ref(), PubkyClientError::RequestRejected { status: s, .. } if *s == status)),
                    "{err:?}"
                );
                assert!(
                    !RetryScheduler::should_enqueue_related_event(&err),
                    "{err:?}"
                );
                assert!(!err.should_not_retry_now(), "{err:?}");
            }
        }
    }

    /// An oversized body is a permanent size failure, not retried.
    #[test]
    fn too_large_is_a_size_failure() {
        let err = hs_error(HsOp::GetBlob, HsErrorKind::TooLarge { got: 10, max: 5 });

        assert!(matches!(err, EventProcessorError::FetchSizeExceeded(10, 5)));
        assert!(!RetryScheduler::should_enqueue_related_event(&err));
    }

    /// The message names the homeserver and carries the homeserver's answer.
    #[test]
    fn message_names_the_homeserver_and_the_status() {
        let err = hs_error(
            HsOp::GetResource,
            HsErrorKind::ServerError(502, "bad gateway".into()),
        );

        let message = err.to_string();
        assert!(
            message.contains("1hb71xx9km3f4pw5izsy1gn19ff1uuuqonw4mcygzobwkryujoiy"),
            "{message}"
        );
        assert!(message.contains("HTTP 502: bad gateway"), "{message}");
    }

    /// A fetch error the retry queue takes (a 5xx, a 429, a 408, a timeout, a PKARR
    /// failure or a client not yet initialised) is retried with the transient class and never
    /// stops the batch; a 404 is dropped. After the flip step a fetch error on a `social/v1`
    /// profile PUT is a `v1` user's, so none of these lifts the retry limit.
    #[test]
    fn retried_fetch_errors_take_the_transient_class_and_keep_the_limit() {
        for err in [
            hs_error(HsOp::GetResource, HsErrorKind::ServerError(500, "".into())),
            hs_error(HsOp::GetResource, HsErrorKind::RateLimited("".into(), None)),
            hs_error(HsOp::GetResource, HsErrorKind::Rejected(408, "".into())),
            hs_error(HsOp::GetResource, HsErrorKind::Timeout),
            hs_error(
                HsOp::GetResource,
                HsErrorKind::Sdk("could not resolve".into()),
            ),
            EventProcessorError::from(PubkyClientError::NotInitialized),
            EventProcessorError::from(PubkyClientError::PkarrFailed(PkarrError::InvalidRecord(
                "`_pubky` target `example.com`".into(),
            ))),
        ] {
            assert!(
                RetryScheduler::should_enqueue_related_event(&err),
                "{err:?}"
            );
            assert!(!err.should_not_retry_now(), "{err:?}");
            assert!(!err.is_flip_failed(), "{err:?}");
        }

        let not_found = hs_error(HsOp::GetResource, HsErrorKind::NotFound("".into()));
        assert!(!RetryScheduler::should_enqueue_related_event(&not_found));
        assert!(!not_found.is_flip_failed());
    }

    /// The copy's disk error never stops a batch: one unreadable folder must not stall the
    /// user's reads. Its retry class is the flip's, whose `FlipFailed` wraps it. A file
    /// PUT's own failed write stays a counted retry.
    #[test]
    fn migration_disk_failure_is_a_per_event_error_wrapped_by_the_flip() {
        let err = EventProcessorError::migration_disk_failed("No space left on device");

        assert!(
            matches!(err, EventProcessorError::MigrationDiskFailed(ref m) if m == "No space left on device")
        );
        assert!(!err.should_not_retry_now(), "{err}");
        assert!(RetryScheduler::should_enqueue_related_event(&err), "{err}");

        let flip = EventProcessorError::FlipFailed {
            step: "copy",
            source: Box::new(err),
        };
        assert!(flip.is_flip_failed(), "{flip}");
        assert!(!flip.should_not_retry_now(), "{flip}");

        let file_write = EventProcessorError::static_save_failed("No space left on device");
        assert!(!file_write.should_not_retry_now(), "{file_write}");
        assert!(RetryScheduler::should_enqueue_related_event(&file_write));
    }

    /// A reference outbox nothing can parse reads the same on a retry: should one ever leave
    /// the reference code, which clears it, it is a data anomaly, dropped and never a batch stop.
    #[test]
    fn an_unreadable_outbox_is_never_retried() {
        let err = EventProcessorError::from(ModelError::UnreadableOutbox("expected value".into()));

        assert!(
            matches!(err, EventProcessorError::DataAnomaly(ref m) if m == "expected value"),
            "{err:?}"
        );
        assert!(!RetryScheduler::should_enqueue_related_event(&err), "{err}");
        assert!(!err.should_not_retry_now(), "{err}");
        assert!(!err.is_flip_failed(), "{err}");
    }

    /// A reference write that found its post changed (a newer version, a delete) is retried
    /// on purpose, per event: enqueued, never a batch stop, never a flip failure.
    #[test]
    fn a_stale_write_is_retried_per_event() {
        let err = EventProcessorError::from(ModelError::StaleWrite("post changed".into()));

        assert!(
            matches!(err, EventProcessorError::StaleWrite(ref m) if m == "post changed"),
            "{err:?}"
        );
        assert!(RetryScheduler::should_enqueue_related_event(&err), "{err}");
        assert!(!err.should_not_retry_now(), "{err}");
        assert!(!err.is_missing_dependency(), "{err}");
        assert!(!err.is_flip_failed(), "{err}");
    }

    #[test]
    fn a_fetch_404_does_not_end_the_read() {
        let err = EventProcessorError::from(PubkyClientError::NotFound404 {
            message: "Not found".to_string(),
        });
        assert!(
            !err.should_not_retry_now(),
            "a 404 on an event's fetch must not end the read"
        );
    }

    /// A failed flip step names the step and its cause, and takes one retry class whatever
    /// the cause's: enqueued, no batch stop, the transient backoff and limit, and the flip's
    /// unlimited rule. Each source has a class of its own that the wrapper overrides.
    #[test]
    fn a_failed_flip_step_names_its_cause_and_keeps_one_retry_class() {
        let sources = [
            EventProcessorError::GraphQueryFailed(true, "connection refused".to_string()),
            EventProcessorError::IndexOperationFailed(false, "wrong type".to_string()),
            EventProcessorError::DataAnomaly("keyset scan cannot advance".to_string()),
        ];
        for source in sources {
            let cause = source.to_string();
            let err = EventProcessorError::FlipFailed {
                step: "posts",
                source: Box::new(source),
            };

            let message = err.to_string();
            assert!(message.contains("step `posts`"), "{message}");
            assert!(message.contains(&cause), "{message}");

            assert!(err.is_flip_failed(), "{err:?}");
            assert!(
                RetryScheduler::should_enqueue_related_event(&err),
                "{err:?}"
            );
            assert!(!err.should_not_retry_now(), "{err:?}");
            assert!(!err.is_missing_dependency(), "{err:?}");
        }
    }
}
