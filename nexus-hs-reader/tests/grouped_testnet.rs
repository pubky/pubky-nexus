//! Grouped `/events-stream` reads against a testnet homeserver from the pinned `nook-hs` SDK. Needs the
//! Postgres named by `TEST_PUBKY_CONNECTION_STRING`, as the watcher's tests do.

use std::sync::Arc;

use nexus_hs_reader::homeserver::{
    HomeserverClient, HsErrorKind, HsOp, HsStreamEvent, PubkyHomeserverClient, MAX_GROUPED_USERS,
};
use pubky::{ClientId, Keypair, PublicKey};
use pubky_social_specs::PubkyId;
use pubky_testnet::Testnet;

fn cursors(events: &[HsStreamEvent]) -> Vec<u64> {
    events.iter().map(|event| event.cursor).collect()
}

#[tokio_shared_rt::test(shared)]
async fn reads_up_to_fifty_users_in_one_request() -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let hs = PubkyId::from(homeserver.clone());
    let pubky = testnet.sdk()?;
    let client = PubkyHomeserverClient::new(Arc::new(pubky.clone()), 1024);

    // Three users, writing in turns so their events interleave on the homeserver.
    let mut users: Vec<PublicKey> = Vec::new();
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let signer = pubky.signer(Keypair::random());
        signer.signup(&homeserver, None).await?;
        users.push(signer.public_key());
        sessions.push(
            signer
                .signin(ClientId::new("nexus-hs-reader.test")?)
                .await?,
        );
    }
    for round in 0..3 {
        for session in &sessions {
            session
                .storage()
                .put(format!("/pub/test/{round}"), "x")
                .await?
                .error_for_status()?;
        }
    }

    let from_start: Vec<(PublicKey, u64)> = users.iter().map(|user| (user.clone(), 0)).collect();

    // Each user's events, as one request each would read them.
    let mut alone = Vec::new();
    for user in &users {
        alone.push(client.user_events(&hs, user, 0, 100).await?);
    }
    assert!(alone.iter().all(|events| events.len() == 3), "{alone:?}");

    // One request reads the same events, split by user, each in cursor order.
    let grouped = client.user_events_grouped(&hs, &from_start, 100).await?;
    assert!(!grouped.full);
    for ((user, read), alone) in grouped.users.iter().zip(&alone) {
        let read = read.as_ref().expect("read");
        assert!(read.iter().all(|event| event.owner() == user));
        assert_eq!(cursors(read), cursors(alone));
    }

    // `limit` caps the whole request: the first 4 events across the users, in cursor order.
    let capped = client.user_events_grouped(&hs, &from_start, 4).await?;
    assert!(capped.full);
    let mut read: Vec<u64> = capped
        .users
        .iter()
        .flat_map(|(_, read)| cursors(read.as_ref().expect("read")))
        .collect();
    read.sort();
    let mut all: Vec<u64> = alone.iter().flat_map(|events| cursors(events)).collect();
    all.sort();
    assert_eq!(read, all[..4]);

    // Each user resumes from their own cursor.
    let resumed: Vec<(PublicKey, u64)> = users
        .iter()
        .zip(&alone)
        .map(|(user, events)| (user.clone(), events[1].cursor))
        .collect();
    let grouped = client.user_events_grouped(&hs, &resumed, 100).await?;
    for ((_, read), alone) in grouped.users.iter().zip(&alone) {
        assert_eq!(cursors(read.as_ref().expect("read")), [alone[2].cursor]);
    }

    // A user the homeserver does not know fails the request: each user is then read alone.
    let stranger = Keypair::random().public_key();
    let mut with_stranger = from_start.clone();
    with_stranger.insert(1, (stranger.clone(), 0));
    let grouped = client.user_events_grouped(&hs, &with_stranger, 100).await?;
    assert_eq!(grouped.users.len(), 4);
    assert_eq!(grouped.users[1].0, stranger);
    let error = grouped.users[1].1.as_ref().unwrap_err();
    assert_eq!(error.op, HsOp::UserEvents);
    assert!(matches!(error.kind, HsErrorKind::NotFound(_)), "{error:?}");
    for (index, alone) in [(0, &alone[0]), (2, &alone[1]), (3, &alone[2])] {
        let read = grouped.users[index].1.as_ref().expect("read");
        assert_eq!(cursors(read), cursors(alone));
    }

    // More than 50 users is refused before any request.
    let crowd: Vec<(PublicKey, u64)> = (0..=MAX_GROUPED_USERS)
        .map(|_| (Keypair::random().public_key(), 0))
        .collect();
    let error = client
        .user_events_grouped(&hs, &crowd, 10)
        .await
        .unwrap_err();
    assert!(matches!(error.kind, HsErrorKind::Malformed(_)), "{error:?}");
    Ok(())
}
