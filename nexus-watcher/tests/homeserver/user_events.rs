//! The `/events-stream` request the client builds: which homeserver and user it asks, from
//! which cursor and for which folders, and that a rate-limited request fails as such. The
//! count is capped by the client itself (`read_user_events`), so it is covered by a unit test
//! instead.

use std::time::{Duration, Instant};

use super::profile;
use crate::event_processor::utils::watcher::{
    retrieve_and_handle_event_line, unrank_user, WatcherTest,
};
use nexus_common::types::DynError;
use nexus_watcher::errors::EventProcessorError;
use pubky::{Keypair, PublicKey, ResourcePath};
use pubky_social_specs::PubkyId;
use pubky_testnet::pubky_homeserver::{
    ConfigToml, GlobPattern, HttpMethod, LimitKeyType, PathLimit,
};

/// A user's events come from the homeserver they are asked of, not the one their PKARR
/// record names, and a later request from the last cursor returns only the events after it.
#[tokio_shared_rt::test(shared)]
async fn test_user_events_come_from_the_homeserver_after_the_cursor() -> Result<(), DynError> {
    let mut test = WatcherTest::setup(None).await?;
    let user_kp = Keypair::random();
    let user_id = test.create_user(&user_kp, &profile("first")).await?;
    test.create_profile(&user_kp, &profile("second")).await?;
    // The user's PKARR record now names another homeserver, so only a request to the one
    // asked finds these events.
    let other_hs = test.testnet.create_random_homeserver().await?.public_key();
    test.register_user_in_hs(&user_kp, &other_hs).await?;
    let client = &test.event_processor_runner.client;
    let user_pk = user_kp.public_key();

    let first = client
        .user_events(&test.homeserver_id, &user_pk, 0, 1)
        .await?;

    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].owner().z32(), user_id);

    let cursor = first[0].cursor;
    let rest = client
        .user_events(&test.homeserver_id, &user_pk, cursor, 100)
        .await?;

    // The key now names the other homeserver, so the usual cleanup helper would delete the
    // profile there, where it never was. Undo `create_user` through the DEL handler instead.
    unrank_user(&user_id).await?;
    retrieve_and_handle_event_line(
        &format!("DEL pubky://{user_id}/pub/pubky.app/profile.json"),
        &test.homeserver_id,
        test.event_processor_runner.event_handler.clone(),
    )
    .await?;

    assert_eq!(rest.len(), 1, "{rest:?}");
    assert!(rest[0].cursor > cursor, "{rest:?}");
    assert_eq!(rest[0].owner().z32(), user_id);

    Ok(())
}

/// A user's events come from the folders Nexus reads only: a file they wrote in another
/// app's folder is not among them, whatever came before and after it, while a file in the
/// `social` namespace is, and so is their `pubky.app` profile.
#[tokio_shared_rt::test(shared)]
async fn test_user_events_leave_out_the_folders_of_other_apps() -> Result<(), DynError> {
    let mut test = WatcherTest::setup(None).await?;
    let user_kp = Keypair::random();
    let user_id = test.create_user(&user_kp, &profile("user")).await?;
    let elsewhere: ResourcePath = "/pub/example.app/notes/1".parse()?;
    test.put(&user_kp, &elsewhere, "a note").await?;
    // Not a resource of the epoch, so reading it changes nothing in Nexus.
    let social: ResourcePath = "/pub/social/v1/notes/1".parse()?;
    test.put(&user_kp, &social, "a note").await?;
    let client = &test.event_processor_runner.client;

    let events = client
        .user_events(&test.homeserver_id, &user_kp.public_key(), 0, 100)
        .await?;

    test.cleanup_user(&user_kp).await?;

    let uris: Vec<&str> = events.iter().map(|event| event.uri()).collect();
    assert_eq!(
        uris,
        [
            format!("pubky://{user_id}/pub/pubky.app/profile.json"),
            format!("pubky://{user_id}/pub/social/v1/notes/1"),
        ]
    );

    Ok(())
}

/// A homeserver in `test`'s network that answers one `/events-stream` request a second per
/// client address, and 429 to the rest.
async fn homeserver_allowing_one_stream_request_a_second(
    test: &mut WatcherTest,
) -> Result<PublicKey, DynError> {
    // No database URL: the testnet gives the homeserver a throwaway database on the
    // stack's Postgres, from `TEST_PUBKY_CONNECTION_STRING`, as it does for its own.
    let mut config = ConfigToml::default_test_config();
    config.drive.rate_limits.push(PathLimit {
        path: GlobPattern::new("/events-stream"),
        method: HttpMethod::from(http::Method::GET),
        quota: "1r/s".parse()?,
        key: LimitKeyType::Ip,
        burst: None,
        whitelist: vec![],
    });
    let homeserver = test
        .testnet
        .create_homeserver_with(config, Keypair::random())
        .await?;
    Ok(homeserver.public_key())
}

/// A rate-limited `/events-stream` request fails at once, as the homeserver's rate limit: a
/// homeserver that allows one such request a second answers the second request in a row with
/// a 429, which the client does not wait out. The failure carries the wait the homeserver's
/// `Retry-After` asked for, after which the user's task reads again.
#[tokio_shared_rt::test(shared)]
async fn test_rate_limited_user_events_fail_as_the_event_streams_rate_limit() -> Result<(), DynError>
{
    let mut test = WatcherTest::setup(None).await?;
    let hs = homeserver_allowing_one_stream_request_a_second(&mut test).await?;
    let user_kp = Keypair::random();
    test.register_user_in_hs(&user_kp, &hs).await?;
    let client = &test.event_processor_runner.client;
    let hs_id = PubkyId::from(hs);
    let user_pk = user_kp.public_key();

    client.user_events(&hs_id, &user_pk, 0, 10).await?;
    let asked_again = Instant::now();
    let error = client
        .user_events(&hs_id, &user_pk, 0, 10)
        .await
        .expect_err("the second request in a row is rate limited");

    assert!(
        asked_again.elapsed() < Duration::from_secs(1),
        "the client should not wait out a 429, took {:?}",
        asked_again.elapsed()
    );
    let error = EventProcessorError::from(error);
    assert!(
        matches!(
            error,
            EventProcessorError::HsEventsStreamRateLimited {
                retry_after: Some(_)
            }
        ),
        "{error:?}"
    );

    Ok(())
}
