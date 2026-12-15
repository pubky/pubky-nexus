use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::Result;
use chrono::Utc;
use nexus_common::db::{PubkyClientError, PubkyClientResult, RedisOps};
use nexus_common::models::homeserver::Homeserver;
use nexus_common::models::user::{
    set_user_homeserver, set_user_homeserver_stale, user_hs_cursor_key, Epoch,
    PkdnsHomeserverResolver, PkdnsRecord, UserDetails, UserHsCursor,
};
use nexus_common::types::DynError;
use nexus_common::utils::test_utils::random_pubky_id;
use nexus_common::WatcherConfig;
use nexus_watcher::errors::EventProcessorError;
use nexus_watcher::events::retry::{IndexKey, InitialBackoff, RetryScheduler, RetryStore};
use nexus_watcher::events::{DefaultEventHandler, Event, EventHandler, EventType, ParseResult};
use nexus_watcher::homeserver::{HomeserverClient, HsError, HsErrorKind, HsStreamEvent};
use nexus_watcher::service::indexer::RATE_LIMITED_FETCH_ATTEMPTS;
use nexus_watcher::service::{ReadOutcome, UserEventProcessor};
use pubky::{Keypair, PubkyResource, PublicKey};
use pubky_social_specs::legacy_v0::traits::{HashId, TimestampId};
use pubky_social_specs::legacy_v0::{
    blob_uri_builder, file_uri_builder, PubkyAppBlob, PubkyAppFile,
};
use pubky_social_specs::PubkyId;
use tokio::sync::watch;

use crate::service::utils::{
    create_mock_handler, new_in_memory_store, setup, MockHomeserverClient,
};

const PROFILE: &str = "/pub/pubky.app/profile.json";

/// An unrecognized event is skipped and the cursor moves past it; a recognized one is
/// handled, as read from the user's homeserver.
#[tokio_shared_rt::test(shared)]
async fn skips_unrecognized_events() -> Result<(), DynError> {
    setup().await?;
    let user = User::create().await?;
    let source = Arc::new(MockHomeserverClient::default().with_events(vec![vec![
        user.event(1, "/pub/other.app/profile.json")?,
        user.event(2, PROFILE)?,
    ]]));
    let handler = create_mock_handler(Ok(()), None);

    let outcome = user
        .processor(handler.clone(), source.clone())
        .read()
        .await?;

    assert_eq!(outcome, ReadOutcome::CaughtUp);
    assert_eq!(handler.get_handle_count(), 1);
    // The handler stores the line with the key of the homeserver it was read from.
    assert_eq!(handler.get_handled_homeserver_ids(), [user.hs_id.as_str()]);
    assert_eq!(source.calls().await, [user.id.as_str()]);
    assert_eq!(user.cursor().await?, Some(2));

    Ok(())
}

/// The stored cursor and the configured limit are what the homeserver is asked with.
#[tokio_shared_rt::test(shared)]
async fn asks_from_the_stored_cursor_with_the_limit() -> Result<(), DynError> {
    setup().await?;
    let user = User::create().await?;
    user.set_cursor(42).await?;
    let source = Arc::new(MockHomeserverClient::default());

    let outcome = user
        .processor_with(create_mock_handler(Ok(()), None), source.clone(), 17)
        .read()
        .await?;

    assert_eq!(outcome, ReadOutcome::Idle);
    assert_eq!(
        source.call_details().await,
        [(user.hs_id.clone(), user.id.clone(), 42, 17)]
    );

    Ok(())
}

/// A read that brings fewer events than the limit leaves the user caught up; one that fills
/// the limit says more are waiting.
#[tokio_shared_rt::test(shared)]
async fn a_read_that_fills_the_limit_says_more_are_waiting() -> Result<(), DynError> {
    setup().await?;
    let user = User::create().await?;
    let source = Arc::new(MockHomeserverClient::default().with_events(vec![
        vec![user.event(1, PROFILE)?, user.event(2, PROFILE)?],
        vec![user.event(3, PROFILE)?],
    ]));
    let processor = user.processor_with(create_mock_handler(Ok(()), None), source, 2);

    assert_eq!(processor.read().await?, ReadOutcome::More);
    assert_eq!(processor.read().await?, ReadOutcome::CaughtUp);
    assert_eq!(processor.read().await?, ReadOutcome::Idle);
    assert_eq!(user.cursor().await?, Some(3));

    Ok(())
}

/// A cursor that cannot be read fails the read before the homeserver is asked.
#[tokio_shared_rt::test(shared)]
async fn a_cursor_read_error_fails_the_read_before_the_fetch() -> Result<(), DynError> {
    setup().await?;
    let user = User::create().await?;
    // A JSON document where the cursor sorted set should be
    UserHsCursor
        .put_index_json(&user_hs_cursor_key(&user.id), Some("Sorted".into()), None)
        .await?;
    let source = Arc::new(MockHomeserverClient::default());

    let err = user
        .processor(create_mock_handler(Ok(()), None), source.clone())
        .read()
        .await
        .unwrap_err();

    assert!(
        matches!(err, EventProcessorError::IndexOperationFailed(..)),
        "{err:?}"
    );
    assert!(err.is_ours(), "a Redis failure is tried again soon");
    assert!(source.calls().await.is_empty());

    Ok(())
}

/// An event whose cursor is not above the one before it rejects the whole batch: nothing is
/// handled, the cursor stays, and the failure is the homeserver's.
#[tokio_shared_rt::test(shared)]
async fn an_out_of_order_batch_is_rejected_whole() -> Result<(), DynError> {
    setup().await?;
    let user = User::create().await?;
    let source = Arc::new(
        MockHomeserverClient::default()
            .with_events(vec![vec![user.event(5, PROFILE)?, user.event(4, PROFILE)?]]),
    );
    let handler = create_mock_handler(Ok(()), None);

    let err = user
        .processor(handler.clone(), source)
        .read()
        .await
        .unwrap_err();

    assert!(
        matches!(
            err,
            EventProcessorError::EventCursorOutOfOrder {
                cursor: 4,
                cursor_floor: 5,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(!err.is_ours(), "the homeserver sent it");
    assert_eq!(handler.get_handle_count(), 0);
    assert_eq!(user.cursor().await?, None);

    Ok(())
}

/// A homeserver cannot rewind a stored cursor, nor return the event at it again: fetches
/// are cursor-exclusive, so both are replays, not progress.
#[tokio_shared_rt::test(shared)]
async fn events_at_or_below_the_stored_cursor_are_rejected() -> Result<(), DynError> {
    setup().await?;
    for replayed in [9, 10] {
        let user = User::create().await?;
        user.set_cursor(10).await?;
        let source = Arc::new(
            MockHomeserverClient::default().with_events(vec![vec![user.event(replayed, PROFILE)?]]),
        );
        let handler = create_mock_handler(Ok(()), None);

        let err = user
            .processor(handler.clone(), source)
            .read()
            .await
            .unwrap_err();

        assert!(
            matches!(
                err,
                EventProcessorError::EventCursorOutOfOrder {
                    cursor_floor: 10,
                    ..
                }
            ),
            "cursor {replayed}: {err:?}"
        );
        assert_eq!(handler.get_handle_count(), 0, "cursor {replayed}");
        assert_eq!(user.cursor().await?, Some(10), "cursor {replayed}");
    }

    Ok(())
}

/// An event of another user ends the read, whatever its path: the events before it are
/// handled and the cursor stops at the last of them.
#[tokio_shared_rt::test(shared)]
async fn another_users_event_ends_the_read_at_the_last_safe_cursor() -> Result<(), DynError> {
    setup().await?;
    let user = User::create().await?;
    let other_user_id = random_pubky_id().to_string();
    let source = Arc::new(MockHomeserverClient::default().with_events(vec![vec![
        user.event(100, PROFILE)?,
        // Not a path Nexus indexes: skipped for its own user, but not for another's.
        stream_event(101, &other_user_id, "/pub/other.app/profile.json")?,
        user.event(102, PROFILE)?,
    ]]));
    let handler = create_mock_handler(Ok(()), None);

    let err = user
        .processor(handler.clone(), source)
        .read()
        .await
        .unwrap_err();

    match err {
        EventProcessorError::UserIdMismatch {
            hs_id,
            expected_user_id,
            event_user_id,
        } => {
            assert_eq!(hs_id, user.hs_id);
            assert_eq!(expected_user_id, user.id);
            assert_eq!(event_user_id, other_user_id);
        }
        other => panic!("expected UserIdMismatch, got {other:?}"),
    }
    assert_eq!(handler.get_handle_count(), 1);
    assert_eq!(user.cursor().await?, Some(100));

    Ok(())
}

/// A failure of the `/events-stream` request fails the read, as the homeserver's failure.
#[tokio_shared_rt::test(shared)]
async fn event_stream_failures_fail_the_read() -> Result<(), DynError> {
    setup().await?;
    let failures = [
        HsErrorKind::transport("connection refused"),
        HsErrorKind::ServerError(530, "Event stream request failed with status 530".into()),
        HsErrorKind::RateLimited("rate limited".into(), None),
        HsErrorKind::NotFound("user not found".into()),
        HsErrorKind::Rejected(400, "bad request".into()),
    ];
    for failure in failures {
        let user = User::create().await?;
        let source =
            Arc::new(MockHomeserverClient::default().with_results(vec![Err(failure.clone())]));
        let handler = create_mock_handler(Ok(()), None);

        let err = user
            .processor(handler.clone(), source)
            .read()
            .await
            .unwrap_err();

        assert!(!err.is_ours(), "{failure:?} is the homeserver's: {err:?}");
        assert_eq!(handler.get_handle_count(), 0, "{failure:?}");
        assert_eq!(user.cursor().await?, None, "{failure:?}");
    }

    Ok(())
}

/// A failure met while handling an event that is not worth stopping for (a 5xx or a
/// connection failure on a file fetch, which a user can point at any host) stays that
/// event's: it is queued for retry and the read goes on.
#[tokio_shared_rt::test(shared)]
async fn a_transient_handler_failure_is_queued_and_the_read_goes_on() -> Result<(), DynError> {
    setup().await?;
    let failures: [EventProcessorError; 2] = [
        PubkyClientError::ServerError5xx {
            message: "File request failed with status 500".into(),
        }
        .into(),
        // Not a transport failure of the event stream, though it reads like one
        PubkyClientError::RequestFailed {
            message: "connection refused".into(),
        }
        .into(),
    ];
    for failure in failures {
        let user = User::create().await?;
        let source = Arc::new(MockHomeserverClient::default().with_events(vec![vec![
            user.event(1, "/pub/pubky.app/posts/0000000000001")?,
            user.event(2, "/pub/pubky.app/posts/0000000000002")?,
        ]]));
        let handler = create_mock_handler(Err(failure.clone()), None);
        let store = new_in_memory_store();

        let outcome = user
            .processor_queueing_to(handler.clone(), source, store.clone())
            .read()
            .await?;

        assert_eq!(outcome, ReadOutcome::CaughtUp, "{failure:?}");
        assert_eq!(handler.get_handle_count(), 2, "{failure:?}");
        assert_eq!(user.cursor().await?, Some(2), "{failure:?}");
        for post in ["0000000000001", "0000000000002"] {
            assert!(user.queued(&store, post).await?, "{failure:?}: {post}");
        }
    }

    Ok(())
}

/// A handler failure that should not be retried now ends the read at its event, with the
/// cursor before it.
#[tokio_shared_rt::test(shared)]
async fn a_not_retry_now_handler_failure_ends_the_read_and_keeps_the_cursor() -> Result<(), DynError>
{
    setup().await?;
    let user = User::create().await?;
    let source =
        Arc::new(MockHomeserverClient::default().with_events(vec![vec![user.event(9, PROFILE)?]]));
    let handler = create_mock_handler(
        Err(EventProcessorError::IndexOperationFailed(
            true,
            "redis unavailable".into(),
        )),
        None,
    );

    let err = user
        .processor(handler.clone(), source)
        .read()
        .await
        .unwrap_err();

    assert!(
        matches!(err, EventProcessorError::IndexOperationFailed(true, _)),
        "{err:?}"
    );
    assert_eq!(handler.get_handle_count(), 1);
    assert_eq!(user.cursor().await?, None);

    Ok(())
}

/// A content fetch that is rate limited ends the read at its event, so the next read starts
/// from it and the user's events stay in order. Once that has happened
/// [`RATE_LIMITED_FETCH_ATTEMPTS`] times in a row, the event is queued for retry and the
/// read goes on, so a host that always answers 429 does not hold up the user for good.
#[tokio_shared_rt::test(shared)]
async fn a_rate_limited_content_fetch_is_read_again_then_queued() -> Result<(), DynError> {
    setup().await?;
    let user = User::create().await?;
    let batch = || -> Result<Vec<HsStreamEvent>, DynError> {
        Ok(vec![
            user.event(1, PROFILE)?,
            user.event(2, "/pub/pubky.app/posts/0000000000002")?,
            user.event(3, "/pub/pubky.app/posts/0000000000003")?,
        ])
    };
    // The first read is asked from the start; every later one from the profile's cursor.
    let mut batches = vec![batch()?];
    for _ in 1..RATE_LIMITED_FETCH_ATTEMPTS {
        batches.push(batch()?.split_off(1));
    }
    let source = Arc::new(MockHomeserverClient::default().with_events(batches));
    // Every post's fetch is rate limited; the profile's is not.
    let rate_limited: EventProcessorError = PubkyClientError::TooManyRequests429 {
        message: "slow down".into(),
    }
    .into();
    let handler = create_mock_handler(Err(rate_limited), Some("/posts/"));
    let store = new_in_memory_store();
    let processor = user.processor_queueing_to(handler.clone(), source, store.clone());

    for attempt in 1..RATE_LIMITED_FETCH_ATTEMPTS {
        let err = processor.read().await.unwrap_err();

        assert!(err.is_rate_limited_fetch(), "attempt {attempt}: {err:?}");
        assert!(err.is_ours(), "attempt {attempt}: tried again soon");
        assert_eq!(user.cursor().await?, Some(1), "attempt {attempt}");
        assert!(
            !user.queued(&store, "0000000000002").await?,
            "attempt {attempt}"
        );
    }

    // The last attempt queues post 2 and goes on to post 3, whose own attempts start over:
    // its first rate-limited fetch ends the read.
    let err = processor.read().await.unwrap_err();
    assert!(err.is_rate_limited_fetch(), "{err:?}");
    assert_eq!(user.cursor().await?, Some(2));
    assert!(user.queued(&store, "0000000000002").await?);
    assert!(!user.queued(&store, "0000000000003").await?);

    Ok(())
}

/// A shutdown signalled before the read leaves the homeserver unasked.
#[tokio_shared_rt::test(shared)]
async fn does_not_fetch_when_shutdown_is_already_set() -> Result<(), DynError> {
    setup().await?;
    let user = User::create().await?;
    let source =
        Arc::new(MockHomeserverClient::default().with_events(vec![vec![user.event(1, PROFILE)?]]));
    let handler = create_mock_handler(Ok(()), None);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    shutdown_tx
        .send(true)
        .expect("shutdown receiver should exist");

    let outcome = user
        .processor_with_shutdown(handler.clone(), source.clone(), shutdown_rx)
        .read()
        .await?;

    assert_eq!(outcome, ReadOutcome::Idle);
    assert!(source.calls().await.is_empty());
    assert_eq!(handler.get_handle_count(), 0);

    Ok(())
}

/// A shutdown signalled during a read ends it after the event in progress, whose cursor is
/// kept.
#[tokio_shared_rt::test(shared)]
async fn shutdown_during_a_read_stops_after_the_event_in_progress() -> Result<(), DynError> {
    setup().await?;
    let user = User::create().await?;
    let source = Arc::new(
        MockHomeserverClient::default()
            .with_events(vec![vec![user.event(1, PROFILE)?, user.event(2, PROFILE)?]]),
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let handler = Arc::new(ShutdownOnFirstHandle::new(shutdown_tx));

    user.processor_with_shutdown(handler.clone(), source, shutdown_rx)
        .read()
        .await?;

    assert_eq!(handler.handle_count(), 1);
    assert_eq!(user.cursor().await?, Some(1));

    Ok(())
}

/// What happens to a user while a read is fetching their events.
enum ChangeDuringFetch {
    /// Their record names another homeserver or none, so the resolver marks the mapping stale.
    MarkedStale,
    /// They are bound to another homeserver.
    BoundElsewhere,
    /// Their stored cursor moves to this one, past the events being fetched, so the cursor
    /// of the last of them can no longer be stored: a cursor never moves back.
    CursorMovedTo(u64),
}

/// A homeserver whose answer to a fetch of a user's events arrives after something about
/// the user has changed. For the mapping: a user's task is stopped only at the next sync with
/// the graph, so the mapping it was started for is not always the one that holds when the
/// events arrive.
struct ChangesDuringFetch {
    inner: MockHomeserverClient,
    change: ChangeDuringFetch,
}

#[async_trait::async_trait]
impl PkdnsHomeserverResolver for ChangesDuringFetch {
    async fn resolve_record(&self, user_pk: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
        self.inner.resolve_record(user_pk).await
    }
}

#[async_trait::async_trait]
impl HomeserverClient for ChangesDuringFetch {
    async fn user_events(
        &self,
        hs: &PubkyId,
        user: &PublicKey,
        cursor: u64,
        limit: u16,
    ) -> Result<Vec<HsStreamEvent>, HsError> {
        let user_id = user.z32();
        match self.change {
            ChangeDuringFetch::MarkedStale => set_user_homeserver_stale(&user_id, true, None)
                .await
                .expect("the mapping goes stale"),
            ChangeDuringFetch::BoundElsewhere => set_user_homeserver(&user_id, &random_pubky_id())
                .await
                .expect("the mapping changes"),
            ChangeDuringFetch::CursorMovedTo(cursor) => UserHsCursor::write(&user_id, hs, cursor)
                .await
                .expect("the cursor moves"),
        }
        self.inner.user_events(hs, user, cursor, limit).await
    }

    async fn get_resource(
        &self,
        hs: &PubkyId,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError> {
        self.inner.get_resource(hs, resource).await
    }

    async fn get_blob(
        &self,
        hs: Option<&PubkyId>,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError> {
        self.inner.get_blob(hs, resource).await
    }
}

/// Runs one read of a user during which their mapping changes while their events are
/// fetched. Returns the read's outcome, how many events were handled and the user's cursor
/// after.
async fn read_while_the_mapping_changes(
    change: ChangeDuringFetch,
) -> Result<(ReadOutcome, usize, Option<isize>), DynError> {
    setup().await?;
    let user = User::create().await?;
    user.set_cursor(10).await?;
    let inner = MockHomeserverClient::default().with_events(vec![vec![
        user.event(11, "/pub/pubky.app/posts/0000000000001")?,
        user.event(12, PROFILE)?,
    ]]);
    let handler = create_mock_handler(Ok(()), None);

    let outcome = user
        .processor(
            handler.clone(),
            Arc::new(ChangesDuringFetch { inner, change }),
        )
        .read()
        .await?;

    Ok((outcome, handler.get_handle_count(), user.cursor().await?))
}

/// A user whose mapping went stale while their events were fetched is indexed nowhere
/// until a record names the stored homeserver again, so the fetched events are left
/// unread: none is handled and the cursor stays, for the read after the mapping recovers.
#[tokio_shared_rt::test(shared)]
async fn leaves_events_of_a_user_marked_stale_during_the_fetch() -> Result<(), DynError> {
    let read = read_while_the_mapping_changes(ChangeDuringFetch::MarkedStale).await?;

    assert_eq!(read, (ReadOutcome::Idle, 0, Some(10)));

    Ok(())
}

/// A user bound to another homeserver while their events were fetched is read there:
/// what this homeserver still holds for them, a wipe after a move included, is not
/// theirs to index any more.
#[tokio_shared_rt::test(shared)]
async fn leaves_events_of_a_user_bound_elsewhere_during_the_fetch() -> Result<(), DynError> {
    let read = read_while_the_mapping_changes(ChangeDuringFetch::BoundElsewhere).await?;

    assert_eq!(read, (ReadOutcome::Idle, 0, Some(10)));

    Ok(())
}

/// A cursor that cannot be stored fails the read, though every event was handled: the next
/// read starts from where this one did, so it must come after a backoff and not at once, as
/// it would after a read that filled the limit.
#[tokio_shared_rt::test(shared)]
async fn a_cursor_that_cannot_be_stored_fails_the_read() -> Result<(), DynError> {
    setup().await?;
    let user = User::create().await?;
    let inner = MockHomeserverClient::default()
        .with_events(vec![vec![user.event(1, PROFILE)?, user.event(2, PROFILE)?]]);
    let source = Arc::new(ChangesDuringFetch {
        inner,
        change: ChangeDuringFetch::CursorMovedTo(1_000),
    });
    let handler = create_mock_handler(Ok(()), None);

    let err = user
        .processor_with(handler.clone(), source, 2)
        .read()
        .await
        .unwrap_err();

    assert!(
        matches!(err, EventProcessorError::IndexOperationFailed(..)),
        "{err:?}"
    );
    assert!(err.is_ours(), "a Redis failure is tried again soon");
    assert_eq!(handler.get_handle_count(), 2);
    assert_eq!(user.cursor().await?, Some(1_000));

    Ok(())
}

/// The handler [`DefaultEventHandler::from_config`] builds resolves users' homeservers
/// through its client: a file whose source user the client resolves to a blacklisted
/// homeserver is refused, without any network.
#[tokio_shared_rt::test(shared)]
async fn test_handler_from_config_resolves_homeservers_through_its_client() -> Result<()> {
    setup().await?;

    let blacklisted_hs = random_pubky_id();
    let source_user = Keypair::random();
    let blob_uri = blob_uri_builder(
        source_user.public_key().z32(),
        PubkyAppBlob::new(b"blob".to_vec()).create_id(),
    );
    let file = PubkyAppFile {
        name: "file".to_string(),
        content_type: "text/plain".to_string(),
        src: blob_uri,
        size: 4,
        created_at: Utc::now().timestamp_millis(),
    };
    let file_uri = file_uri_builder(random_pubky_id().to_string(), file.create_id());
    let client = Arc::new(
        MockHomeserverClient::default()
            .with_homeserver_of(source_user, blacklisted_hs.clone())
            .with_resource(&file_uri, serde_json::to_vec(&file)?),
    );
    let mut config = WatcherConfig::default();
    config.stack.net.external_hs_pk_blacklist = vec![blacklisted_hs.clone()];
    let files = tempfile::TempDir::new()?;
    config.stack.files_path = files.path().to_path_buf();
    let handler = DefaultEventHandler::from_config(&config, client);

    let ParseResult::Parsed(event) = Event::parse_event(&format!("PUT {file_uri}"))? else {
        panic!("the file event should parse");
    };
    let err = handler
        .handle(&event, &random_pubky_id())
        .await
        .unwrap_err();

    assert!(
        matches!(&err, EventProcessorError::HsBlacklisted { hs_id } if *hs_id == blacklisted_hs.to_string()),
        "{err:?}"
    );

    Ok(())
}

/// A user hosted on a homeserver of their own, both in the graph.
struct User {
    id: String,
    pk: PublicKey,
    homeserver_id: PubkyId,
    hs_id: String,
}

impl User {
    async fn create() -> Result<Self, DynError> {
        let homeserver_id = PubkyId::from(Keypair::random().public_key());
        Homeserver::new(homeserver_id.clone())
            .put_to_graph()
            .await?;

        let pk = Keypair::random().public_key();
        let user_id = PubkyId::from(pk.clone());
        UserDetails {
            id: user_id.clone(),
            name: "user-event-processor-test-user".into(),
            bio: None,
            status: None,
            links: Vec::new(),
            image: None,
            indexed_at: Utc::now().timestamp_millis(),
            deleted: false,
            epoch: Epoch::V0,
        }
        .put_to_graph()
        .await?;
        set_user_homeserver(&user_id, &homeserver_id).await?;

        Ok(Self {
            id: user_id.to_string(),
            pk,
            hs_id: homeserver_id.to_string(),
            homeserver_id,
        })
    }

    /// A DEL of the user's resource at `path`.
    fn event(&self, cursor: u64, path: &str) -> Result<HsStreamEvent, DynError> {
        stream_event(cursor, &self.id, path)
    }

    /// The user's stored cursor on their homeserver, if any.
    async fn cursor(&self) -> Result<Option<isize>, DynError> {
        let key = user_hs_cursor_key(&self.id);
        Ok(UserHsCursor::check_sorted_set_member(None, &key, &[&self.hs_id]).await?)
    }

    async fn set_cursor(&self, cursor: u64) -> Result<(), DynError> {
        let key = user_hs_cursor_key(&self.id);
        let member = [(cursor as f64, self.hs_id.as_str())];
        Ok(UserHsCursor::put_index_sorted_set(&key, &member, None, None).await?)
    }

    /// Whether the user's post `post_id` waits in `store` for a retry.
    async fn queued(&self, store: &Arc<dyn RetryStore>, post_id: &str) -> Result<bool, DynError> {
        let uri = format!("pubky://{}/pub/pubky.app/posts/{post_id}", self.id);
        Ok(store.get(&IndexKey::for_uri(&uri)).await?.is_some())
    }

    fn processor(
        &self,
        handler: Arc<dyn EventHandler>,
        source: Arc<dyn HomeserverClient>,
    ) -> Arc<UserEventProcessor> {
        self.processor_with(handler, source, 100)
    }

    fn processor_with(
        &self,
        handler: Arc<dyn EventHandler>,
        source: Arc<dyn HomeserverClient>,
        limit: u16,
    ) -> Arc<UserEventProcessor> {
        self.build(
            handler,
            source,
            limit,
            new_in_memory_store(),
            watch::channel(false).1,
        )
    }

    fn processor_queueing_to(
        &self,
        handler: Arc<dyn EventHandler>,
        source: Arc<dyn HomeserverClient>,
        store: Arc<dyn RetryStore>,
    ) -> Arc<UserEventProcessor> {
        self.build(handler, source, 100, store, watch::channel(false).1)
    }

    fn processor_with_shutdown(
        &self,
        handler: Arc<dyn EventHandler>,
        source: Arc<dyn HomeserverClient>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Arc<UserEventProcessor> {
        self.build(handler, source, 100, new_in_memory_store(), shutdown_rx)
    }

    fn build(
        &self,
        handler: Arc<dyn EventHandler>,
        source: Arc<dyn HomeserverClient>,
        limit: u16,
        store: Arc<dyn RetryStore>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Arc<UserEventProcessor> {
        let retry_scheduler = Arc::new(RetryScheduler::new(
            store,
            InitialBackoff {
                missing_dep_ms: 60_000,
                transient_ms: 10_000,
            },
        ));
        Arc::new(UserEventProcessor::new(
            self.homeserver_id.clone(),
            self.pk.clone(),
            limit,
            handler,
            source,
            retry_scheduler,
            shutdown_rx,
        ))
    }
}

fn stream_event(cursor: u64, user_id: &str, path: &str) -> Result<HsStreamEvent, DynError> {
    let user_pk: PublicKey = user_id.parse()?;

    Ok(HsStreamEvent::new(
        EventType::Del,
        &PubkyResource::new(user_pk, path)?,
        cursor,
    ))
}

/// Test handler that signals shutdown after handling its first event.
struct ShutdownOnFirstHandle {
    shutdown_tx: watch::Sender<bool>,
    handle_count: AtomicUsize,
}

impl ShutdownOnFirstHandle {
    fn new(shutdown_tx: watch::Sender<bool>) -> Self {
        Self {
            shutdown_tx,
            handle_count: AtomicUsize::new(0),
        }
    }

    fn handle_count(&self) -> usize {
        self.handle_count.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl EventHandler for ShutdownOnFirstHandle {
    async fn handle(
        &self,
        _event: &Event,
        _homeserver_id: &PubkyId,
    ) -> Result<(), EventProcessorError> {
        if self.handle_count.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = self.shutdown_tx.send(true);
        }

        Ok(())
    }
}
