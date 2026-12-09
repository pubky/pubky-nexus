//! N7 on a testnet homeserver: the Nook indexes a user through their session, holds their indexer lock, and a change
//! by someone they follow reaches their folder within about 15 s. Needs the Postgres named by
//! `TEST_PUBKY_CONNECTION_STRING`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nexus_nook::index::layout::{folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::schedule::{LockState, INDEXER_LOCK};
use nexus_nook::store::{IndexFiles, IndexWrites, SessionFiles, UserIndex, FOLLOWS_PREFIX};
use nexus_nook::Indexing;
use pubky::{ClientId, Keypair, PubkySession};
use pubky_testnet::Testnet;
use tokio::sync::watch;

async fn put(session: &PubkySession, path: &str) -> anyhow::Result<()> {
    session
        .storage()
        .put(path, "{}")
        .await?
        .error_for_status()?;
    Ok(())
}

async fn until<F: std::future::Future<Output = bool>>(
    what: &str,
    limit: Duration,
    mut check: impl FnMut() -> F,
) {
    let start = Instant::now();
    while !check().await {
        assert!(start.elapsed() < limit, "{what} within {limit:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[tokio_shared_rt::test(shared)]
async fn a_change_by_someone_the_user_follows_reaches_their_folder_within_seconds(
) -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let pubky = testnet.sdk()?;
    let client_id = ClientId::new("nexus-nook.test").expect("static client id is valid");
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let signer = pubky.signer(Keypair::random());
        signer.signup(&homeserver, None).await?;
        sessions.push(signer.signin(client_id.clone()).await?);
    }
    let ids: Vec<String> = sessions
        .iter()
        .map(|session| session.info().public_key().z32())
        .collect();
    let (seed, ann) = (ids[0].clone(), ids[1].clone());
    put(&sessions[0], &format!("{FOLLOWS_PREFIX}{ann}.json")).await?;
    put(&sessions[1], "/pub/social/v1/tags/TAGID0000004").await?;

    let (reader_options, schedule_options) = Indexing::options();
    let indexing = Arc::new(Indexing::new(
        &pubky,
        "nook-test",
        reader_options,
        schedule_options,
    ));
    let files = Arc::new(SessionFiles::new(sessions[0].clone()));
    indexing.add_user(&seed, files.clone()).await?;
    let (stop, shutdown) = watch::channel(false);
    let running = tokio::spawn({
        let indexing = indexing.clone();
        async move { indexing.run(shutdown).await }
    });

    // The folder had no `hot`: the first write folds it, and the Nook takes the user's indexer lock.
    let hot = full_path(&hot_path(&folder_of(&SOCIAL_GROUPS)));
    until("the first fold", Duration::from_secs(30), || {
        let files = files.clone();
        let hot = hot.clone();
        async move { files.read(&hot).await.ok().flatten().is_some() }
    })
    .await;
    until("the indexer lock", Duration::from_secs(30), || {
        let held = indexing.scheduler.lock_state(&seed) == Some(LockState::Held);
        async move { held }
    })
    .await;
    assert!(
        files
            .lock(INDEXER_LOCK, Duration::from_secs(30))
            .await
            .is_err(),
        "a device cannot take the lock the Nook holds"
    );

    // Ann tags something; it reaches the user's folder within about 15 s.
    let path = "/pub/social/v1/tags/TAGID0000005";
    put(&sessions[1], path).await?;
    let written = Instant::now();
    until("the new tag in the folder", Duration::from_secs(15), || {
        let files = files.clone();
        let seed = seed.clone();
        async move {
            let (index, _) = UserIndex::load(files.as_ref(), &seed).await;
            index
                .scopes
                .values()
                .flatten()
                .flat_map(|run| &run.entries)
                .any(|entry| entry.path() == path)
        }
    })
    .await;
    eprintln!("the tag reached the folder in {:?}", written.elapsed());

    stop.send(true)?;
    running.await?;
    let device = files.lock(INDEXER_LOCK, Duration::from_secs(30)).await;
    assert!(device.is_ok(), "the Nook let the lock go at shutdown");
    Ok(())
}
