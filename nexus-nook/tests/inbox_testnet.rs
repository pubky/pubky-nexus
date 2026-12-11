//! N9 on a testnet homeserver: a stranger replies to the user's post and pings their inbox; the Nook, holding the
//! user's indexer lock, saves the reply and the stranger's profile in the user's folder as leaves and acknowledges the
//! ping. A ping with nothing behind it is acknowledged and writes nothing. Once the Nook stops, a device takes the lock
//! and receives instead. Needs the Postgres named by `TEST_PUBKY_CONNECTION_STRING`.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nexus_nook::inbox::INBOX_DIR;
use nexus_nook::index::layout::{folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::schedule::{LockState, INDEXER_LOCK};
use nexus_nook::store::{IndexFiles, IndexWrites, SessionFiles, UserIndex};
use nexus_nook::Indexing;
use pubky::{ClientId, FetchOptions, Keypair, OutgoingPing, PubkySession};
use pubky_social_specs::{post_uri_builder, validate_timestamp_id_format};
use pubky_testnet::Testnet;
use tokio::sync::watch;

const PROFILE: &str = "/pub/social/v1/profile.json";

async fn put(session: &PubkySession, path: &str, body: String) -> anyhow::Result<()> {
    session
        .storage()
        .put(path, body)
        .await?
        .error_for_status()?;
    Ok(())
}

/// A post id dated now, as pubky-app mints them.
fn post_id() -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros();
    let bits = micros << 1;
    let id: String = (0..13)
        .map(|i| ALPHABET[((bits >> (5 * (12 - i))) & 31) as usize] as char)
        .collect();
    assert!(validate_timestamp_id_format(&id).is_ok(), "{id}");
    id
}

fn version_path(id: &str) -> String {
    format!("/pub/social/v1/posts/{id}/{id}.json")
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

/// Whether the folder, loaded as a device loads it, holds a run of `author`'s `group` with `path`.
async fn holds(files: &SessionFiles, seed: &str, author: &str, group: &str, path: &str) -> bool {
    let (index, _) = UserIndex::load(files, seed).await;
    index
        .scopes
        .iter()
        .filter(|(key, _)| key.author == author && key.group == group)
        .flat_map(|(_, runs)| runs)
        .flat_map(|run| &run.entries)
        .any(|entry| entry.path() == path)
}

/// The pings waiting in the user's index inbox.
async fn pending(session: &PubkySession) -> usize {
    session
        .inbox()
        .fetch(FetchOptions {
            inbox: Some(INBOX_DIR.to_owned()),
            ..FetchOptions::default()
        })
        .await
        .map_or(usize::MAX, |pings| pings.len())
}

fn ping(to: &PubkySession, payload: Option<String>) -> OutgoingPing {
    OutgoingPing {
        recipient: to.info().public_key().clone(),
        inbox: INBOX_DIR.to_owned(),
        payload,
        ttl: None,
    }
}

#[tokio_shared_rt::test(shared)]
async fn a_strangers_reply_reaches_the_folder_by_inbox_and_the_ping_is_acknowledged(
) -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let pubky = testnet.sdk()?;
    let client_id = ClientId::new("nexus-nook.test").expect("static client id is valid");
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let signer = pubky.signer(Keypair::random());
        signer.signup(&homeserver, None).await?;
        sessions.push(signer.signin(client_id.clone()).await?);
    }
    let ids: Vec<String> = sessions
        .iter()
        .map(|session| session.info().public_key().z32())
        .collect();
    // Dave and Erin are in no circle of the user's.
    let (seed, dave) = (ids[0].clone(), ids[1].clone());
    let (alice, daves, erins) = (&sessions[0], &sessions[1], &sessions[2]);
    let hers = post_id();
    put(
        alice,
        &version_path(&hers),
        r#"{"content":"hello","kind":"short"}"#.into(),
    )
    .await?;
    put(daves, PROFILE, r#"{"name":"Dave"}"#.into()).await?;

    let (mut reader_options, schedule_options) = Indexing::options();
    reader_options.leaves = true;
    let indexing = Arc::new(Indexing::new(
        &pubky,
        "nook-test",
        reader_options,
        schedule_options,
    ));
    let files = Arc::new(SessionFiles::new(alice.clone()));
    indexing.add_user(&seed, files.clone()).await?;
    indexing.inbox.start(&seed, Arc::new(alice.clone()));
    let (stop, shutdown) = watch::channel(false);
    let running = tokio::spawn({
        let indexing = indexing.clone();
        async move { indexing.run(shutdown).await }
    });
    let hot = full_path(&hot_path(&folder_of(&SOCIAL_GROUPS)));
    until("the first fold", Duration::from_secs(30), || {
        let (files, hot) = (files.clone(), hot.clone());
        async move { files.read(&hot).await.ok().flatten().is_some() }
    })
    .await;
    let scheduler = indexing.scheduler.clone();
    until("the indexer lock", Duration::from_secs(30), || {
        let held = scheduler.lock_state(&seed) == Some(LockState::Held);
        async move { held }
    })
    .await;
    let marker = format!("{INBOX_DIR}.inbox");
    until("the inbox to open", Duration::from_secs(10), || {
        let (files, marker) = (files.clone(), marker.clone());
        async move { files.read(&marker).await.ok().flatten().is_some() }
    })
    .await;

    // Dave replies to her post and pings her inbox with the reply's link.
    let reply = post_id();
    put(
        daves,
        &version_path(&reply),
        serde_json::json!({"content": "hi Alice", "kind": "short", "parent": post_uri_builder(seed.clone(), hers.clone())})
            .to_string(),
    )
    .await?;
    let sent = Instant::now();
    daves
        .inbox()
        .send(&ping(
            alice,
            Some(post_uri_builder(dave.clone(), reply.clone())),
        ))
        .await?;
    let group = format!("post:{reply}");
    until(
        "Dave's reply in her folder",
        Duration::from_secs(20),
        || {
            let files = files.clone();
            let (seed, dave, group, path) = (
                seed.clone(),
                dave.clone(),
                group.clone(),
                version_path(&reply),
            );
            async move { holds(&files, &seed, &dave, &group, &path).await }
        },
    )
    .await;
    eprintln!("the reply reached the folder in {:?}", sent.elapsed());
    assert!(holds(&files, &seed, &dave, "profile", PROFILE).await);
    until("the ping acknowledged", Duration::from_secs(10), || async {
        pending(alice).await == 0
    })
    .await;

    // Erin pings with nothing behind it: acknowledged, nothing written.
    let writes = scheduler.writes(&seed);
    erins
        .inbox()
        .send(&ping(alice, Some("not a link".into())))
        .await?;
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(pending(alice).await, 0, "Erin's ping acknowledged");
    assert_eq!(scheduler.writes(&seed), writes, "nothing written for it");

    // Dave replies again, edits the reply and deletes its first version: the post lives on in the edit, which is saved.
    let second = post_id();
    let first_version = version_path(&second);
    let reply_body = |content: &str| {
        serde_json::json!({"content": content, "kind": "short", "parent": post_uri_builder(seed.clone(), hers.clone())})
            .to_string()
    };
    put(daves, &first_version, reply_body("first")).await?;
    let edited = format!("/pub/social/v1/posts/{second}/{}.json", post_id());
    put(daves, &edited, reply_body("edited")).await?;
    daves
        .storage()
        .delete(&first_version)
        .await?
        .error_for_status()?;
    daves
        .inbox()
        .send(&ping(
            alice,
            Some(post_uri_builder(dave.clone(), second.clone())),
        ))
        .await?;
    let group = format!("post:{second}");
    until(
        "Dave's edited reply in her folder",
        Duration::from_secs(20),
        || {
            let files = files.clone();
            let (seed, dave, group, path) =
                (seed.clone(), dave.clone(), group.clone(), edited.clone());
            async move { holds(&files, &seed, &dave, &group, &path).await }
        },
    )
    .await;
    until("the ping acknowledged", Duration::from_secs(10), || async {
        pending(alice).await == 0
    })
    .await;

    // Stopped, the Nook lets the lock go: a device takes it and receives.
    stop.send(true)?;
    running.await?;
    files.lock(INDEXER_LOCK, Duration::from_secs(30)).await?;
    Ok(())
}
