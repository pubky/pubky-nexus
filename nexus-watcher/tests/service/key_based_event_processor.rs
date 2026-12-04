use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use nexus_common::db::{exec_single_row, graph::Query, RedisOps};
use nexus_common::models::homeserver::{Homeserver, HsBlacklist};
use nexus_common::models::user::{
    set_user_homeserver, set_user_homeserver_stale, user_hs_cursor_key, Epoch,
    PkdnsHomeserverResolver, PkdnsLookupError, PkdnsRecord, UserDetails, UserHsCursor,
};
use nexus_common::types::DynError;
use nexus_common::utils::test_utils::{random_pubky_id, NOT_A_PUBLIC_KEY};
use nexus_common::WatcherConfig;
use nexus_watcher::errors::{EventProcessorError, HsRequestError};
use nexus_watcher::events::retry::{InitialBackoff, RetryScheduler};
use nexus_watcher::events::Event;
use nexus_watcher::events::Handler;
use nexus_watcher::service::indexer::{KeyBasedEventProcessor, Run, RunError};
use nexus_watcher::service::runner::{UserNotFoundBackoff, UserResumePoints};
use nexus_watcher::service::stats::TurnStatus;
use nexus_watcher::service::{Cycle, KeyBasedEventProcessorRunner, KEY_BASED_RUN_BUDGET};
use pubky::{EventCursor, Keypair, PubkyResource, PublicKey};
use pubky_social_specs::PubkyId;
use pubky_watcher::{
    EventHandler, EventType, FeedReader, HsError, HsErrorKind, ResourceReader, StreamEvent,
    StreamReader,
};
use tokio::sync::watch;

use crate::service::utils::{
    create_mock_handler, new_in_memory_store, setup, MockHomeserverClient,
};

#[tokio_shared_rt::test(shared)]
async fn key_based_processor_skips_unrecognized_events() -> Result<(), DynError> {
    setup().await?;

    // Create a homeserver with one hosted user to resolve during the run.
    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let user_id = create_user_on_homeserver(&homeserver).await?;

    // Return one unrecognized event followed by one valid pubky.app event for the same user.
    let source = Arc::new(MockHomeserverClient::default().with_events(vec![vec![
        stream_event(1, &user_id, "/pub/other.app/profile.json")?,
        stream_event(2, &user_id, "/pub/pubky.app/profile.json")?,
    ]]));

    let handler = create_mock_handler(Ok(()), None);
    let hs_id = homeserver.id.to_string();
    let processor = processor(homeserver, handler.clone(), source.clone());

    processor.run().await?;

    // The unrecognized event is skipped, while the valid event is handled.
    assert_eq!(handler.get_handle_count(), 1);
    // As read from this homeserver, whose key the handler stores with the line.
    assert_eq!(handler.get_handled_homeserver_ids(), vec![hs_id]);

    // The processor fetched events only for the hosted user.
    assert_eq!(source.calls().await, vec![user_id]);

    Ok(())
}

/// The per-user read keeps tombstoned users: the profile write that clears a
/// tombstone can only be seen by reading them, so dropping them here would
/// make tombstoning a one-way door.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_reads_tombstoned_users() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let user_id = create_user_on_homeserver(&homeserver).await?;
    UserDetails::tombstone(&PubkyId::try_from(user_id.as_str())?)
        .put_to_graph()
        .await?;

    let source = Arc::new(MockHomeserverClient::default());
    let processor = processor(
        homeserver,
        create_mock_handler(Ok(()), None),
        source.clone(),
    );

    processor.run().await?;

    assert_eq!(source.calls().await, vec![user_id]);

    Ok(())
}

#[tokio_shared_rt::test(shared)]
async fn key_based_processor_rejects_unrecognized_event_for_mismatched_user() -> Result<(), DynError>
{
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let mismatched_user_id = random_pubky_id().to_string();
    let cursor_key = user_hs_cursor_key(&user_id);
    UserHsCursor::put_index_sorted_set(&cursor_key, &[(10.0, hs_id.as_str())], None, None).await?;

    let source = Arc::new(MockHomeserverClient::default().with_events(vec![vec![
        stream_event(100, &mismatched_user_id, "/pub/other.app/profile.json")?,
        stream_event(101, &user_id, "/pub/pubky.app/profile.json")?,
    ]]));
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source);

    processor.run().await?;

    assert_eq!(handler.get_handle_count(), 0);
    assert_eq!(user_cursor(&user_id, &hs_id).await?, Some(10));

    Ok(())
}

#[tokio_shared_rt::test(shared)]
async fn key_based_processor_stops_mismatched_user_stream_but_continues_other_users(
) -> Result<(), DynError> {
    setup().await?;

    // Create a homeserver with two hosted users to resolve during the run.
    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let user_a_id = create_user_on_homeserver(&homeserver).await?;
    let user_b_id = create_user_on_homeserver(&homeserver).await?;

    // This ID is not hosted on the homeserver; it simulates a malicious or broken event source.
    let user_c_id = random_pubky_id().to_string();

    // For the first hosted user, return an event whose URI belongs to a different user.
    // The following valid event for the same hosted user must not be processed after that mismatch.
    let source = Arc::new(MockHomeserverClient::default().with_user_events(vec![
        (
            user_a_id.clone(),
            vec![
                stream_event(1, &user_c_id, "/pub/pubky.app/profile.json")?,
                stream_event(2, &user_a_id, "/pub/pubky.app/profile.json")?,
            ],
        ),
        // For the second hosted user, return a valid event to prove processing continues.
        (
            user_b_id.clone(),
            vec![stream_event(3, &user_b_id, "/pub/pubky.app/profile.json")?],
        ),
    ]));

    // Wire the processor to the user-keyed mock source and handler.
    let handler = create_mock_handler(Ok(()), None);
    let hs_id = homeserver.id.to_string();
    let processor = processor(homeserver, handler.clone(), source.clone());

    // Run one processing pass. User-level mismatches should be logged and skipped, not fail the run.
    let result = processor.run().await;

    assert!(result.is_ok());

    // Both hosted users were fetched from the same homeserver despite the first user's mismatch.
    let calls = source.calls().await;
    assert_eq!(calls.len(), 2);
    assert!(calls.contains(&user_a_id));
    assert!(calls.contains(&user_b_id));

    // Only the other user's event was handled; the valid event after the mismatch was skipped.
    let handled_uris = handler.get_handled_uris();
    assert_eq!(handled_uris.len(), 1);
    assert!(handled_uris.iter().all(|uri| !uri.contains(&user_a_id)));
    assert!(handled_uris.iter().any(|uri| uri.contains(&user_b_id)));

    // The mismatched user's cursor must not be persisted: the bad event is the first in the
    // batch, so `latest_cursor` is never set and no write to the USER_HS_CURSOR set should occur.
    let cursor_a =
        UserHsCursor::check_sorted_set_member(None, &user_hs_cursor_key(&user_a_id), &[&hs_id])
            .await?;
    assert!(
        cursor_a.is_none(),
        "user_a cursor must not be advanced past the mismatched event, got {cursor_a:?}",
    );

    Ok(())
}

/// Verifies an empty hosted-user set exits successfully without fetching events.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_returns_ok_without_users() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let source = Arc::new(MockHomeserverClient::default());
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source.clone());

    processor.run().await?;

    assert!(source.calls().await.is_empty());
    assert_eq!(handler.get_handle_count(), 0);

    Ok(())
}

/// Verifies invalid resolved user IDs are skipped while valid users still run.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_skips_invalid_resolved_user_id() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let valid_user_id = create_user_on_homeserver(&homeserver).await?;
    let invalid_user_id = "not-a-pubky-user";
    create_invalid_user_on_homeserver(&homeserver, invalid_user_id).await?;

    let source = Arc::new(MockHomeserverClient::default().with_user_events(vec![(
        valid_user_id.clone(),
        vec![stream_event(
            1,
            &valid_user_id,
            "/pub/pubky.app/profile.json",
        )?],
    )]));
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source.clone());

    processor.run().await?;

    assert_eq!(source.calls().await, vec![valid_user_id]);
    assert_eq!(handler.get_handle_count(), 1);

    Ok(())
}

/// Verifies Redis cursor read failures abort before fetching user events.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_propagates_cursor_read_errors() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let cursor_key = user_hs_cursor_key(&user_id);
    // A JSON document where the cursor sorted set should be
    UserHsCursor
        .put_index_json(&cursor_key, Some("Sorted".into()), None)
        .await?;

    let source = Arc::new(MockHomeserverClient::default());
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler, source.clone());

    let err = processor.run().await.unwrap_err();

    assert_internal_index_operation_failed(err);
    assert!(source.calls().await.is_empty());

    Ok(())
}

/// Verifies stored per-user cursors and configured limits are passed to the source.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_passes_stored_cursor_and_limit_to_source() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let cursor_key = user_hs_cursor_key(&user_id);
    UserHsCursor::put_index_sorted_set(&cursor_key, &[(42.0, hs_id.as_str())], None, None).await?;

    let source = Arc::new(MockHomeserverClient::default());
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor_with_limit(homeserver, handler, source.clone(), 17);

    processor.run().await?;

    assert_eq!(source.call_details().await, vec![(hs_id, user_id, 42, 17)]);

    Ok(())
}

/// Verifies successful event processing persists the latest stream cursor.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_persists_latest_cursor_after_success() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(MockHomeserverClient::default().with_events(vec![vec![
        stream_event(1, &user_id, "/pub/pubky.app/profile.json")?,
        stream_event(4, &user_id, "/pub/pubky.app/profile.json")?,
    ]]));
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source);

    processor.run().await?;

    assert_eq!(handler.get_handle_count(), 2);
    assert_eq!(user_cursor(&user_id, &hs_id).await?, Some(4));

    Ok(())
}

/// Verifies an out-of-order stream cursor rejects the whole batch before handling.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_rejects_out_of_order_batch() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(MockHomeserverClient::default().with_events(vec![vec![
        stream_event(4, &user_id, "/pub/pubky.app/profile.json")?,
        stream_event(1, &user_id, "/pub/pubky.app/profile.json")?,
    ]]));
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source);

    let err = processor
        .run()
        .await
        .expect_err("out-of-order cursor must abort the homeserver run");

    // The second event is checked against the first one's cursor, not the stored one.
    assert_internal_event_cursor_out_of_order(err, 1, 4);

    assert_eq!(handler.get_handle_count(), 0);
    assert_eq!(user_cursor(&user_id, &hs_id).await?, None);

    Ok(())
}

/// Verifies an out-of-order cursor backs off the whole external homeserver, so
/// the next runner pass skips it instead of fetching the malformed stream again.
#[tokio_shared_rt::test(shared)]
async fn key_based_runner_backs_off_homeserver_after_out_of_order_cursor() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(MockHomeserverClient::default().with_user_events(vec![(
        user_id.clone(),
        vec![
            stream_event(4, &user_id, "/pub/pubky.app/profile.json")?,
            stream_event(1, &user_id, "/pub/pubky.app/profile.json")?,
        ],
    )]));
    let runner = runner(source.clone());

    runner.run().await?;
    assert!(runner.backoff.should_skip(&hs_id));

    runner.run().await?;
    let target_fetches = source
        .calls()
        .await
        .into_iter()
        .filter(|called_user| called_user == &user_id)
        .count();
    assert_eq!(
        target_fetches, 1,
        "backed-off homeserver must not be fetched again"
    );

    Ok(())
}

/// Verifies a homeserver cannot rewind a stored per-user cursor.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_does_not_rewind_stored_cursor() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let cursor_key = user_hs_cursor_key(&user_id);
    UserHsCursor::put_index_sorted_set(&cursor_key, &[(42.0, hs_id.as_str())], None, None).await?;

    // A malformed or malicious homeserver could return an old event after being
    // asked for cursor 42. The persisted cursor must remain at 42.
    let source = Arc::new(
        MockHomeserverClient::default().with_events(vec![vec![stream_event(
            9,
            &user_id,
            "/pub/pubky.app/profile.json",
        )?]]),
    );
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source);

    let err = processor
        .run()
        .await
        .expect_err("rewound cursor must abort the homeserver run");
    assert_internal_event_cursor_out_of_order(err, 9, 42);

    // The stale event must be rejected before the handler runs (not merely
    // ignored at cursor-write time), and the persisted cursor stays at 42.
    assert_eq!(handler.get_handle_count(), 0);
    assert_eq!(user_cursor(&user_id, &hs_id).await?, Some(42));

    Ok(())
}

/// Verifies an event whose cursor equals the stored one is rejected. Fetches are
/// cursor-exclusive, so re-returning the boundary cursor is a replay, not progress.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_rejects_cursor_equal_to_stored() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let cursor_key = user_hs_cursor_key(&user_id);
    UserHsCursor::put_index_sorted_set(&cursor_key, &[(42.0, hs_id.as_str())], None, None).await?;

    // Asked to continue from 42, the homeserver re-returns the event at 42.
    let source = Arc::new(
        MockHomeserverClient::default().with_events(vec![vec![stream_event(
            42,
            &user_id,
            "/pub/pubky.app/profile.json",
        )?]]),
    );
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source);

    let err = processor
        .run()
        .await
        .expect_err("replayed boundary cursor must abort the homeserver run");
    assert_internal_event_cursor_out_of_order(err, 42, 42);

    // The boundary event must be rejected before the handler runs, and the
    // persisted cursor stays at 42.
    assert_eq!(handler.get_handle_count(), 0);
    assert_eq!(user_cursor(&user_id, &hs_id).await?, Some(42));

    Ok(())
}

/// Verifies cursor persistence stops at the last safe event before a mismatch.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_persists_last_safe_cursor_before_mismatch() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let mismatched_user_id = random_pubky_id().to_string();
    let source = Arc::new(MockHomeserverClient::default().with_events(vec![vec![
        stream_event(5, &user_id, "/pub/pubky.app/profile.json")?,
        stream_event(6, &mismatched_user_id, "/pub/pubky.app/profile.json")?,
    ]]));
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source);

    processor.run().await?;

    assert_eq!(handler.get_handle_count(), 1);
    assert_eq!(user_cursor(&user_id, &hs_id).await?, Some(5));

    Ok(())
}

/// Handler that counts the events it handled.
struct CountingHandler {
    handled: AtomicUsize,
}

#[async_trait::async_trait]
impl EventHandler<Event, EventProcessorError> for CountingHandler {
    async fn handle(
        &self,
        _event: &Event,
        _hs_pubkey: &PublicKey,
    ) -> Result<(), EventProcessorError> {
        self.handled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Verifies a run stops once its budget is spent, so one homeserver cannot hold up the
/// external loop: it still makes progress, stops after the event in progress, keeps the
/// cursor of the last event it handled, and starts no other user.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_stops_at_its_budget() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_a_id = create_user_on_homeserver(&homeserver).await?;
    let user_b_id = create_user_on_homeserver(&homeserver).await?;
    let batch = |user_id: &str| -> Result<Vec<StreamEvent>, DynError> {
        (1..=10)
            .map(|cursor| stream_event(cursor, user_id, "/pub/pubky.app/profile.json"))
            .collect()
    };
    let source = Arc::new(MockHomeserverClient::default().with_user_events(vec![
        (user_a_id.clone(), batch(&user_a_id)?),
        (user_b_id.clone(), batch(&user_b_id)?),
    ]));
    let handler = Arc::new(CountingHandler {
        handled: AtomicUsize::new(0),
    });
    let processor = Arc::new(processor_with_budget(
        homeserver,
        handler.clone(),
        source.clone(),
        Duration::ZERO,
    ));

    let err = processor.run().await.unwrap_err();

    assert!(matches!(err, RunError::BudgetSpent), "got {err:?}");

    let calls = source.calls().await;
    assert_eq!(
        calls,
        [user_a_id.clone().min(user_b_id.clone())],
        "the run starts from the first user in key order, and no other may start once the budget is spent"
    );
    assert_eq!(handler.handled.load(Ordering::SeqCst), 1);
    assert_eq!(
        user_cursor(&calls[0], &hs_id).await?,
        Some(1),
        "the cursor of the last handled event must be kept"
    );

    Ok(())
}

/// Verifies a run whose budget cuts its last user's batch short reports the spent budget
/// too, so a single-user homeserver whose batches never fit is backed off like any other.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_reports_a_budget_spent_on_its_last_user() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let events = (1..=10)
        .map(|cursor| stream_event(cursor, &user_id, "/pub/pubky.app/profile.json"))
        .collect::<Result<Vec<_>, _>>()?;
    let source =
        Arc::new(MockHomeserverClient::default().with_user_events(vec![(user_id.clone(), events)]));
    let processor = Arc::new(processor_with_budget(
        homeserver,
        create_mock_handler(Ok(()), None),
        source,
        Duration::ZERO,
    ));

    let err = processor.run().await.unwrap_err();

    assert!(matches!(err, RunError::BudgetSpent), "got {err:?}");
    assert_eq!(user_cursor(&user_id, &hs_id).await?, Some(1));

    Ok(())
}

/// Verifies runs that stop at their budget take turns over the users: each run starts from
/// the user the last one stopped at, so a homeserver whose full pass never fits the budget
/// still has every user reached.
#[tokio_shared_rt::test(shared)]
async fn key_based_runs_resume_where_the_last_run_stopped() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let user_a_id = create_user_on_homeserver(&homeserver).await?;
    let user_b_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(MockHomeserverClient::default().with_user_events(vec![
        (
            user_a_id.clone(),
            vec![stream_event(1, &user_a_id, "/pub/pubky.app/profile.json")?],
        ),
        (
            user_b_id.clone(),
            vec![stream_event(1, &user_b_id, "/pub/pubky.app/profile.json")?],
        ),
    ]));
    let user_resume_points = Arc::new(UserResumePoints::default());

    for _ in 0..2 {
        let processor = Arc::new(KeyBasedEventProcessor {
            user_resume_points: user_resume_points.clone(),
            ..processor_with_budget(
                Homeserver::new(homeserver.id.clone()),
                create_mock_handler(Ok(()), None),
                source.clone(),
                Duration::ZERO,
            )
        });
        let err = processor.run().await.unwrap_err();
        assert!(matches!(err, RunError::BudgetSpent), "got {err:?}");
    }

    let mut calls = source.calls().await;
    calls.sort();
    let mut expected = vec![user_a_id, user_b_id];
    expected.sort();
    assert_eq!(
        calls, expected,
        "each run must fetch the user the last one left"
    );

    Ok(())
}

/// Verifies a run that spends its budget backs its homeserver off, so a homeserver whose
/// full pass never fits the budget does not take the budget out of every external tick.
#[tokio_shared_rt::test(shared)]
async fn key_based_runner_backs_off_homeserver_after_spent_budget() -> Result<(), DynError> {
    setup().await?;

    let (hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_a_id = create_user_on_homeserver(&homeserver).await?;
    let user_b_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(
        MockHomeserverClient::default()
            .with_user_events(vec![(user_a_id, vec![]), (user_b_id, vec![])]),
    );
    let mut runner = runner(source);
    runner.budget = Duration::ZERO;

    let stats = runner.run().await?.into_stats();

    let run = stats
        .turns
        .iter()
        .find(|run| run.hs_pubkey == hs_keypair.public_key())
        .expect("the homeserver was run");
    assert_eq!(run.status, TurnStatus::BudgetSpent);
    assert!(runner.backoff.should_skip(&hs_id));

    Ok(())
}

/// Verifies a homeserver id in the graph that is not the canonical text of a public key gets
/// no turn: one that is no key, the primary homeserver's key spelled `pk:<z32>`, and another
/// key spelled with non-zero pad bits. A valid homeserver beside them still gets its turn.
#[tokio_shared_rt::test(shared)]
async fn key_based_runner_gives_no_turn_to_a_homeserver_id_that_is_no_canonical_key(
) -> Result<(), DynError> {
    setup().await?;

    let (hs_keypair, homeserver) = create_homeserver().await?;
    create_user_on_homeserver(&homeserver).await?;
    let mut runner = runner(Arc::new(MockHomeserverClient::default()));
    let primary_hs_pubkey = Keypair::random().public_key();
    runner.primary_homeserver = PubkyId::from(primary_hs_pubkey.clone());
    let other_hs_pubkey = Keypair::random().public_key();
    let hs_ids = vec![
        NOT_A_PUBLIC_KEY.to_string(),
        format!("pk:{}", primary_hs_pubkey.z32()),
        with_pad_bits_set(&other_hs_pubkey.z32()),
    ];
    for hs_id in &hs_ids {
        create_user_hosted_by(hs_id).await?;
    }

    let result = runner.run().await;
    exec_single_row(
        Query::new(
            "delete_homeservers_that_are_no_canonical_key",
            "MATCH (hs:Homeserver) WHERE hs.id IN $ids DETACH DELETE hs",
        )
        .param("ids", hs_ids),
    )
    .await?;
    let stats = result?.into_stats();

    assert!(
        stats
            .turns
            .iter()
            .all(|turn| turn.hs_pubkey != primary_hs_pubkey && turn.hs_pubkey != other_hs_pubkey),
        "an id that is not the canonical text of a key must get no turn"
    );
    let turn = stats
        .turns
        .iter()
        .find(|turn| turn.hs_pubkey == hs_keypair.public_key())
        .expect("the valid homeserver was run");
    assert_eq!(turn.status, TurnStatus::Ok);

    Ok(())
}

/// `z32`, the canonical text of a key, with the 4 pad bits of its last character set: the
/// same key to a lenient parser, but not the canonical text.
fn with_pad_bits_set(z32: &str) -> String {
    let (head, last) = z32.split_at(z32.len() - 1);
    let last = match last {
        "y" => "b",
        "o" => "t",
        other => panic!("the last character of a canonical key is y or o, not {other}"),
    };
    format!("{head}{last}")
}

/// Verifies homeserver transport failures abort before fetching subsequent users.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_aborts_on_homeserver_transport_failure() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    create_user_on_homeserver(&homeserver).await?;
    create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(
        MockHomeserverClient::default()
            .with_results(vec![Err(homeserver_event_stream_transport_error())]),
    );
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source.clone());

    let err = processor.run().await.unwrap_err();

    assert_internal_homeserver_transport_failed(err);
    assert_eq!(source.calls().await.len(), 1);
    assert_eq!(handler.get_handle_count(), 0);

    Ok(())
}

/// Verifies a 5xx from the homeserver's event stream aborts the run before
/// fetching the next user, so the runner backs the homeserver off as a whole.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_aborts_on_event_stream_5xx() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    create_user_on_homeserver(&homeserver).await?;
    create_user_on_homeserver(&homeserver).await?;
    let source =
        Arc::new(MockHomeserverClient::default().with_results(vec![Err(event_stream_5xx())]));
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source.clone());

    let err = processor.run().await.unwrap_err();

    assert_internal_event_stream_server_error(err);
    assert_eq!(source.calls().await.len(), 1);
    assert_eq!(handler.get_handle_count(), 0);

    Ok(())
}

/// Verifies a 5xx met while handling an event (a file fetch, which a user can
/// point at any homeserver) stays per-event: it must not abort the run, or one
/// file on a host that always answers 500 would stall the whole homeserver.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_continues_after_5xx_from_event_handler() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let user_a_id = create_user_on_homeserver(&homeserver).await?;
    let user_b_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(MockHomeserverClient::default().with_user_events(vec![
        (
            user_a_id.clone(),
            vec![stream_event(1, &user_a_id, "/pub/pubky.app/profile.json")?],
        ),
        (
            user_b_id.clone(),
            vec![stream_event(1, &user_b_id, "/pub/pubky.app/profile.json")?],
        ),
    ]));
    let handler = create_mock_handler(Err(server_error_5xx()), None);
    let processor = processor(homeserver, handler.clone(), source.clone());

    processor.run().await?;

    let calls = source.calls().await;
    assert_eq!(calls.len(), 2);
    assert!(calls.contains(&user_a_id));
    assert!(calls.contains(&user_b_id));
    assert_eq!(handler.get_handle_count(), 2);

    Ok(())
}

/// Verifies an event-stream 5xx backs off the whole external homeserver, so the
/// next runner pass skips it instead of asking again once per hosted user.
#[tokio_shared_rt::test(shared)]
async fn key_based_runner_backs_off_homeserver_after_event_stream_5xx() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(
        MockHomeserverClient::default()
            .with_user_results(vec![(user_id.clone(), Err(event_stream_5xx()))]),
    );
    let runner = runner(source.clone());

    runner.run().await?;
    assert!(runner.backoff.should_skip(&hs_id));

    runner.run().await?;
    let target_fetches = source
        .calls()
        .await
        .into_iter()
        .filter(|called_user| called_user == &user_id)
        .count();
    assert_eq!(
        target_fetches, 1,
        "backed-off homeserver must not be fetched again"
    );

    Ok(())
}

/// Verifies a client error that merely reads like a connection problem stays per-user:
/// only /events-stream transport failures abort the homeserver run.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_continues_after_retryable_client_error() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let user_a_id = create_user_on_homeserver(&homeserver).await?;
    let user_b_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(MockHomeserverClient::default().with_user_events(vec![
        (
            user_a_id.clone(),
            vec![stream_event(1, &user_a_id, "/pub/pubky.app/profile.json")?],
        ),
        (
            user_b_id.clone(),
            vec![stream_event(1, &user_b_id, "/pub/pubky.app/profile.json")?],
        ),
    ]));
    let handler = create_mock_handler(Err(retryable_client_error()), None);
    let processor = processor(homeserver, handler.clone(), source.clone());

    processor.run().await?;

    let calls = source.calls().await;
    assert_eq!(calls.len(), 2);
    assert!(calls.contains(&user_a_id));
    assert!(calls.contains(&user_b_id));
    assert_eq!(handler.get_handle_count(), 2);

    Ok(())
}

/// Verifies a stream request the homeserver rejects skips only that user.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_continues_after_rejected_stream_request() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let user_a_id = create_user_on_homeserver(&homeserver).await?;
    let user_b_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(MockHomeserverClient::default().with_user_results(vec![
        (
            user_a_id.clone(),
            Err(HsErrorKind::Rejected(400, "bad request".into())),
        ),
        (
            user_b_id.clone(),
            Ok(vec![stream_event(
                9,
                &user_b_id,
                "/pub/pubky.app/profile.json",
            )?]),
        ),
    ]));
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source.clone());

    processor.run().await?;

    let calls = source.calls().await;
    assert_eq!(calls.len(), 2);
    assert!(calls.contains(&user_a_id));
    assert!(calls.contains(&user_b_id));
    assert_eq!(handler.get_handle_count(), 1);

    Ok(())
}

/// Verifies a successful fetch resets the accumulated 404 backoff, so a later 404
/// starts the skip budget over at one run rather than continuing to grow.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_resets_404_backoff_after_success() -> Result<(), DynError> {
    setup().await?;

    let (hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = PubkyId::try_from(hs_keypair.public_key().to_z32().as_str())?;
    let user_id = create_user_on_homeserver(&homeserver).await?;

    // Fetch results in fetch order. Skipped runs do not consume an entry, so this
    // sequence only lists runs where a fetch actually happens.
    let source = Arc::new(MockHomeserverClient::default().with_results(vec![
        Err(user_not_found_error()), // run 1
        Err(user_not_found_error()), // run 3
        Ok(vec![stream_event(
            7,
            &user_id,
            "/pub/pubky.app/profile.json",
        )?]), // run 6
        Err(user_not_found_error()), // run 7
        Err(user_not_found_error()), // run 9
    ]));
    let handler = create_mock_handler(Ok(()), None);
    // Shared across runs so backoff state persists, like the runner-owned backoff.
    let backoff = Arc::new(UserNotFoundBackoff::default());
    let build = || {
        processor_with_backoff(
            Homeserver::new(hs_id.clone()),
            handler.clone(),
            source.clone(),
            backoff.clone(),
        )
    };

    // Run 1: 404 -> budget 1.
    build().run().await?;
    assert_eq!(source.calls().await.len(), 1);

    // Run 2: skipped (budget 1 -> 0).
    build().run().await?;
    assert_eq!(source.calls().await.len(), 1);

    // Run 3: 404 -> budget grows to 2.
    build().run().await?;
    assert_eq!(source.calls().await.len(), 2);

    // Runs 4 and 5: skipped twice (budget 2 -> 0).
    build().run().await?;
    build().run().await?;
    assert_eq!(source.calls().await.len(), 2);

    // Run 6: fetch succeeds, clearing the backoff (and the consecutive-404 count).
    build().run().await?;
    assert_eq!(source.calls().await.len(), 3);
    assert_eq!(handler.get_handle_count(), 1);

    // Run 7: a fresh 404. Because success reset the count, the budget is 1, not 3.
    build().run().await?;
    assert_eq!(source.calls().await.len(), 4);

    // Run 8: skipped exactly once (budget 1 -> 0), proving the count restarted.
    build().run().await?;
    assert_eq!(source.calls().await.len(), 4);

    // Run 9: re-fetched after a single skip.
    build().run().await?;
    assert_eq!(source.calls().await.len(), 5);

    Ok(())
}

/// Verifies a 429 that outlasted the client's retries aborts the homeserver run instead
/// of moving to later users.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_aborts_homeserver_after_exhausted_429_retries() -> Result<(), DynError>
{
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    create_user_on_homeserver(&homeserver).await?;
    create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(
        MockHomeserverClient::default().with_results(vec![Err(too_many_requests_error())]),
    );
    let handler = create_mock_handler(Ok(()), None);
    let processor = processor(homeserver, handler.clone(), source.clone());

    let err = processor.run().await.unwrap_err();

    assert_internal_hs_rate_limit_exhausted(err);
    assert_eq!(source.calls().await.len(), 1);
    assert_eq!(handler.get_handle_count(), 0);

    Ok(())
}

/// Verifies not-retry-now handler failures abort without advancing the cursor.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_aborts_and_keeps_cursor_on_not_retry_now_handler_error(
) -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(
        MockHomeserverClient::default().with_events(vec![vec![stream_event(
            9,
            &user_id,
            "/pub/pubky.app/profile.json",
        )?]]),
    );
    let handler = create_mock_handler(
        Err(EventProcessorError::IndexOperationFailed(
            true,
            "redis unavailable".into(),
        )),
        None,
    );
    let processor = processor(homeserver, handler.clone(), source);

    let err = processor.run().await.unwrap_err();

    assert_internal_not_retry_now_index_operation_failed(err);
    assert_eq!(handler.get_handle_count(), 1);
    assert_eq!(user_cursor(&user_id, &hs_id).await?, None);

    Ok(())
}

/// Verifies an already-signaled shutdown exits before fetching any user events.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_does_not_fetch_when_shutdown_is_already_set() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(MockHomeserverClient::default());
    let handler = create_mock_handler(Ok(()), None);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    shutdown_tx
        .send(true)
        .expect("shutdown receiver should exist");
    let processor =
        processor_with_shutdown(homeserver, handler.clone(), source.clone(), shutdown_rx);

    processor.run().await?;

    assert!(source.calls().await.is_empty());
    assert_eq!(handler.get_handle_count(), 0);

    Ok(())
}

/// Verifies shutdown during one user stops that stream and prevents later users.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_stops_current_and_next_users_after_shutdown() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_a_id = create_user_on_homeserver(&homeserver).await?;
    let user_b_id = create_user_on_homeserver(&homeserver).await?;
    let source = Arc::new(MockHomeserverClient::default().with_user_events(vec![
        (
            user_a_id.clone(),
            vec![
                stream_event(1, &user_a_id, "/pub/pubky.app/profile.json")?,
                stream_event(2, &user_a_id, "/pub/pubky.app/profile.json")?,
            ],
        ),
        (
            user_b_id.clone(),
            vec![
                stream_event(1, &user_b_id, "/pub/pubky.app/profile.json")?,
                stream_event(2, &user_b_id, "/pub/pubky.app/profile.json")?,
            ],
        ),
    ]));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let handler = Arc::new(ShutdownOnFirstHandle::new(shutdown_tx));
    let processor =
        processor_with_shutdown(homeserver, handler.clone(), source.clone(), shutdown_rx);

    processor.run().await?;

    let calls = source.calls().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(handler.handle_count(), 1);
    assert_eq!(user_cursor(&calls[0], &hs_id).await?, Some(1));

    Ok(())
}

/// Verifies the processor refuses to run for a blacklisted HS, aborting before
/// resolving or fetching any user events.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_aborts_blacklisted_homeserver() -> Result<(), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    // A user exists on the HS, but it must never be fetched.
    create_user_on_homeserver(&homeserver).await?;

    let source = Arc::new(MockHomeserverClient::default());
    let handler = create_mock_handler(Ok(()), None);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let blacklist = HsBlacklist::new([homeserver.id.clone()]);
    let processor = Arc::new(processor_with_options(
        homeserver,
        handler.clone(),
        source.clone(),
        100,
        shutdown_rx,
        Arc::new(UserNotFoundBackoff::default()),
        blacklist,
    ));

    let err = processor.run().await.unwrap_err();

    assert_internal_homeserver_blacklisted(err);
    assert!(source.calls().await.is_empty());
    assert_eq!(handler.get_handle_count(), 0);

    Ok(())
}

/// What happens to a user's mapping while a read is fetching their events.
enum MappingChange {
    /// Their record names another homeserver or none, so the resolver marks the mapping stale.
    MarkedStale,
    /// They are bound to another homeserver.
    BoundElsewhere,
}

/// A homeserver whose answer to the first fetch of a user's events arrives after the
/// user's mapping has changed: a read lists its users when it starts and reaches each one
/// later, so the mapping it listed is not the one that holds when the events arrive.
struct MappingChangesDuringFetch {
    inner: MockHomeserverClient,
    change: MappingChange,
}

#[async_trait::async_trait]
impl PkdnsHomeserverResolver for MappingChangesDuringFetch {
    async fn resolve_record(&self, user_pk: &PublicKey) -> Result<PkdnsRecord, PkdnsLookupError> {
        self.inner.resolve_record(user_pk).await
    }
}

#[async_trait::async_trait]
impl FeedReader for MappingChangesDuringFetch {
    async fn read_feed(
        &self,
        hs: &PublicKey,
        cursor: EventCursor,
        limit: u16,
    ) -> Result<Vec<String>, HsError> {
        self.inner.read_feed(hs, cursor, limit).await
    }
}

#[async_trait::async_trait]
impl StreamReader for MappingChangesDuringFetch {
    async fn read_stream(
        &self,
        hs: &PublicKey,
        user: &PublicKey,
        cursor: EventCursor,
        limit: u16,
        path: &str,
    ) -> Result<Vec<StreamEvent>, HsError> {
        let user_id = user.z32();
        match self.change {
            MappingChange::MarkedStale => set_user_homeserver_stale(&user_id, true, None).await,
            MappingChange::BoundElsewhere => {
                set_user_homeserver(&user_id, &random_pubky_id()).await
            }
        }
        .expect("the mapping changes");
        self.inner.read_stream(hs, user, cursor, limit, path).await
    }
}

#[async_trait::async_trait]
impl ResourceReader for MappingChangesDuringFetch {
    async fn read_resource(
        &self,
        hs: &PublicKey,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError> {
        self.inner.read_resource(hs, resource).await
    }

    async fn read_blob(
        &self,
        hs: &PublicKey,
        resource: &PubkyResource,
    ) -> Result<Vec<u8>, HsError> {
        self.inner.read_blob(hs, resource).await
    }

    async fn read_blob_by_record(&self, resource: &PubkyResource) -> Result<Vec<u8>, HsError> {
        self.inner.read_blob_by_record(resource).await
    }
}

/// Runs one read of a homeserver during which its user's mapping changes while their
/// events are fetched. Returns how many events were handled and the user's cursor after.
async fn read_while_the_mapping_changes(
    change: MappingChange,
) -> Result<(usize, Option<isize>), DynError> {
    setup().await?;

    let (_hs_keypair, homeserver) = create_homeserver().await?;
    let hs_id = homeserver.id.to_string();
    let user_id = create_user_on_homeserver(&homeserver).await?;
    let cursor_key = user_hs_cursor_key(&user_id);
    UserHsCursor::put_index_sorted_set(&cursor_key, &[(10.0, hs_id.as_str())], None, None).await?;

    let inner = MockHomeserverClient::default().with_events(vec![vec![
        stream_event(11, &user_id, "/pub/pubky.app/posts/0000000000001")?,
        stream_event(12, &user_id, "/pub/pubky.app/profile.json")?,
    ]]);
    let handler = create_mock_handler(Ok(()), None);
    let processor = Arc::new(KeyBasedEventProcessor {
        client: Arc::new(MappingChangesDuringFetch { inner, change }),
        ..processor_with_options(
            homeserver,
            handler.clone(),
            Arc::new(MockHomeserverClient::default()),
            100,
            watch::channel(false).1,
            Arc::new(UserNotFoundBackoff::default()),
            HsBlacklist::default(),
        )
    });

    processor.run().await?;

    Ok((
        handler.get_handle_count(),
        user_cursor(&user_id, &hs_id).await?,
    ))
}

/// A user whose mapping went stale while their events were fetched is indexed nowhere
/// until a record names the stored homeserver again, so the fetched events are left
/// unread: none is handled and the cursor stays, for the read after the mapping recovers.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_leaves_events_of_a_user_marked_stale_during_the_fetch(
) -> Result<(), DynError> {
    let (handled, cursor) = read_while_the_mapping_changes(MappingChange::MarkedStale).await?;

    assert_eq!((handled, cursor), (0, Some(10)));

    Ok(())
}

/// A user bound to another homeserver while their events were fetched is read there:
/// what this homeserver still holds for them, a wipe after a move included, is not
/// theirs to index any more.
#[tokio_shared_rt::test(shared)]
async fn key_based_processor_leaves_events_of_a_user_bound_elsewhere_during_the_fetch(
) -> Result<(), DynError> {
    let (handled, cursor) = read_while_the_mapping_changes(MappingChange::BoundElsewhere).await?;

    assert_eq!((handled, cursor), (0, Some(10)));

    Ok(())
}

async fn create_homeserver() -> Result<(Keypair, Homeserver), DynError> {
    let keypair = Keypair::random();
    let homeserver_id = PubkyId::try_from(keypair.public_key().to_z32().as_str())?;
    let homeserver = Homeserver::new(homeserver_id);
    homeserver.put_to_graph().await?;
    Ok((keypair, homeserver))
}

async fn create_user_on_homeserver(homeserver: &Homeserver) -> Result<String, DynError> {
    create_user_hosted_by(&homeserver.id).await
}

/// Creates a user hosted by the homeserver whose graph id is `hs_id`, any text.
async fn create_user_hosted_by(hs_id: &str) -> Result<String, DynError> {
    let user_id = random_pubky_id();
    let user = UserDetails {
        id: user_id.clone(),
        name: "key-based-processor-test-user".into(),
        bio: None,
        status: None,
        links: Vec::new(),
        image: None,
        indexed_at: Utc::now().timestamp_millis(),
        deleted: false,
        epoch: Epoch::V0,
    };

    user.put_to_graph().await?;
    set_user_homeserver(&user_id, hs_id).await?;

    Ok(user_id.to_string())
}

async fn create_invalid_user_on_homeserver(
    homeserver: &Homeserver,
    user_id: &str,
) -> Result<(), DynError> {
    exec_single_row(
        Query::new(
            "create_invalid_key_based_user",
            "MERGE (u:User {id: $id}) SET u.name = $name",
        )
        .param("id", user_id.to_string())
        .param("name", "invalid-key-based-processor-test-user".to_string()),
    )
    .await?;
    set_user_homeserver(user_id, &homeserver.id).await?;

    Ok(())
}

async fn user_cursor(user_id: &str, hs_id: &str) -> Result<Option<isize>, DynError> {
    Ok(UserHsCursor::check_sorted_set_member(None, &user_hs_cursor_key(user_id), &[hs_id]).await?)
}

fn stream_event(cursor: u64, user_id: &str, path: &str) -> Result<StreamEvent, DynError> {
    let user_pk: PublicKey = user_id.parse()?;

    Ok(StreamEvent::new(
        EventType::Del,
        &PubkyResource::new(user_pk, path)?,
        EventCursor::new(cursor),
    ))
}

/// The event stream answered 429, after the client's own retries
fn too_many_requests_error() -> HsErrorKind {
    HsErrorKind::RateLimited("rate limited".into())
}

fn user_not_found_error() -> HsErrorKind {
    HsErrorKind::NotFound("user not found".into())
}

fn homeserver_event_stream_transport_error() -> HsErrorKind {
    HsErrorKind::transport("connection refused")
}

fn event_stream_5xx() -> HsErrorKind {
    HsErrorKind::ServerError(530, "Event stream request failed with status 530".into())
}

/// A 5xx on a request other than the event stream, e.g. a file fetch
fn server_error_5xx() -> EventProcessorError {
    HsRequestError::ServerError5xx {
        message: "File request failed with status 500".into(),
    }
    .into()
}

/// Non-transport error type, that happens to have a transport-error-like error message
fn retryable_client_error() -> EventProcessorError {
    HsRequestError::RequestFailed {
        message: "connection refused".into(),
    }
    .into()
}

/// A runner over every active homeserver but a random primary one, fetching from `source`.
fn runner(source: Arc<MockHomeserverClient>) -> KeyBasedEventProcessorRunner {
    let mut runner = KeyBasedEventProcessorRunner::new(
        &WatcherConfig::default(),
        source,
        create_mock_handler(Ok(()), None),
        Arc::new(RetryScheduler::new(
            new_in_memory_store(),
            InitialBackoff {
                missing_dep_ms: 60_000,
                transient_ms: 10_000,
            },
        )),
        watch::channel(false).1,
    );
    runner.monitored_hs_limit = usize::MAX;
    runner.primary_homeserver = random_pubky_id();
    runner
}

fn processor(
    homeserver: Homeserver,
    handler: Arc<Handler>,
    source: Arc<MockHomeserverClient>,
) -> Arc<KeyBasedEventProcessor> {
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    Arc::new(processor_with_options(
        homeserver,
        handler,
        source,
        100,
        shutdown_rx,
        Arc::new(UserNotFoundBackoff::default()),
        HsBlacklist::default(),
    ))
}

/// Builds a processor sharing the given 404 backoff, so its state survives across
/// the per-run processors a test rebuilds (mirroring the long-lived runner backoff).
fn processor_with_backoff(
    homeserver: Homeserver,
    handler: Arc<Handler>,
    source: Arc<MockHomeserverClient>,
    user_not_found_backoff: Arc<UserNotFoundBackoff>,
) -> Arc<KeyBasedEventProcessor> {
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    Arc::new(processor_with_options(
        homeserver,
        handler,
        source,
        100,
        shutdown_rx,
        user_not_found_backoff,
        HsBlacklist::default(),
    ))
}

fn processor_with_limit(
    homeserver: Homeserver,
    handler: Arc<Handler>,
    source: Arc<MockHomeserverClient>,
    limit: u16,
) -> Arc<KeyBasedEventProcessor> {
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    Arc::new(processor_with_options(
        homeserver,
        handler,
        source,
        limit,
        shutdown_rx,
        Arc::new(UserNotFoundBackoff::default()),
        HsBlacklist::default(),
    ))
}

fn processor_with_shutdown(
    homeserver: Homeserver,
    handler: Arc<Handler>,
    source: Arc<MockHomeserverClient>,
    shutdown_rx: watch::Receiver<bool>,
) -> Arc<KeyBasedEventProcessor> {
    Arc::new(processor_with_options(
        homeserver,
        handler,
        source,
        100,
        shutdown_rx,
        Arc::new(UserNotFoundBackoff::default()),
        HsBlacklist::default(),
    ))
}

fn processor_with_budget(
    homeserver: Homeserver,
    handler: Arc<Handler>,
    source: Arc<MockHomeserverClient>,
    budget: Duration,
) -> KeyBasedEventProcessor {
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    KeyBasedEventProcessor {
        budget,
        ..processor_with_options(
            homeserver,
            handler,
            source,
            100,
            shutdown_rx,
            Arc::new(UserNotFoundBackoff::default()),
            HsBlacklist::default(),
        )
    }
}

fn processor_with_options(
    homeserver: Homeserver,
    handler: Arc<Handler>,
    source: Arc<MockHomeserverClient>,
    limit: u16,
    shutdown_rx: watch::Receiver<bool>,
    user_not_found_backoff: Arc<UserNotFoundBackoff>,
    hs_blacklist: HsBlacklist,
) -> KeyBasedEventProcessor {
    KeyBasedEventProcessor {
        hs_pubkey: homeserver.id.to_public_key().expect("a homeserver key"),
        hs_id: homeserver.id,
        limit,
        event_handler: handler,
        client: source,
        user_not_found_backoff,
        hs_blacklist,
        retry_scheduler: Arc::new(RetryScheduler::new(
            new_in_memory_store(),
            InitialBackoff {
                missing_dep_ms: 60_000,
                transient_ms: 10_000,
            },
        )),
        shutdown_rx,
        user_resume_points: Arc::new(UserResumePoints::default()),
        budget: KEY_BASED_RUN_BUDGET,
    }
}

fn assert_internal_index_operation_failed(err: RunError) {
    match err {
        RunError::Internal(EventProcessorError::IndexOperationFailed(_, _)) => {}
        other => panic!("expected internal index operation failure, got {other:?}"),
    }
}

fn assert_internal_not_retry_now_index_operation_failed(err: RunError) {
    match err {
        RunError::Internal(EventProcessorError::IndexOperationFailed(true, _)) => {}
        other => panic!("expected internal not-retry-now index operation failure, got {other:?}"),
    }
}

fn assert_internal_homeserver_transport_failed(err: RunError) {
    match err {
        RunError::Internal(EventProcessorError::HsEventsStreamTransportFailed(_)) => {}
        other => panic!("expected internal homeserver transport failure, got {other:?}"),
    }
}

fn assert_internal_event_stream_server_error(err: RunError) {
    match err {
        RunError::Internal(EventProcessorError::HsEventsStreamServerError(_)) => {}
        other => panic!("expected internal event-stream server error, got {other:?}"),
    }
}

fn assert_internal_homeserver_blacklisted(err: RunError) {
    match err {
        RunError::Internal(EventProcessorError::HsBlacklisted { .. }) => {}
        other => panic!("expected internal HsBlacklisted error, got {other:?}"),
    }
}

fn assert_internal_hs_rate_limit_exhausted(err: RunError) {
    match err {
        RunError::Internal(EventProcessorError::HsEventsStreamRateLimitExhausted) => {}
        other => {
            panic!("expected internal HsEventsStreamRateLimitExhausted error, got {other:?}")
        }
    }
}

/// Asserts `err` is an `EventCursorOutOfOrder` for the homeserver's `cursor`, at or below
/// `cursor_floor`.
fn assert_internal_event_cursor_out_of_order(err: RunError, cursor: u64, cursor_floor: u64) {
    match err {
        RunError::Internal(EventProcessorError::EventCursorOutOfOrder {
            cursor: got_cursor,
            cursor_floor: got_cursor_floor,
            ..
        }) => assert_eq!(
            (got_cursor, got_cursor_floor),
            (cursor, cursor_floor),
            "(cursor, cursor_floor)"
        ),
        other => panic!("expected internal EventCursorOutOfOrder error, got {other:?}"),
    }
}

/// Test handler that signals shutdown after handling its first event.
///
/// This lets shutdown-path tests verify that the processor persists the first
/// safe cursor, stops the current user stream, and does not fetch later users.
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
impl EventHandler<Event, EventProcessorError> for ShutdownOnFirstHandle {
    async fn handle(
        &self,
        _event: &Event,
        _hs_pubkey: &PublicKey,
    ) -> Result<(), EventProcessorError> {
        if self.handle_count.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = self.shutdown_tx.send(true);
        }

        Ok(())
    }
}
