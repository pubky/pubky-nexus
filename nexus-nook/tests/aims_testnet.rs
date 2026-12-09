//! N7b on a testnet homeserver: a reply to the user by someone two hops out, whose changes otherwise wait minutes,
//! reaches the user's folder within about 15 s once the Nook reads its body. Needs the Postgres named by
//! `TEST_PUBKY_CONNECTION_STRING`.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nexus_nook::index::layout::{folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::store::{IndexFiles, SessionFiles, UserIndex, FOLLOWS_PREFIX};
use nexus_nook::Indexing;
use pubky::{ClientId, Keypair, PubkySession};
use pubky_social_specs::validate_timestamp_id_format;
use pubky_testnet::Testnet;
use tokio::sync::watch;

async fn put(session: &PubkySession, path: &str, body: String) -> anyhow::Result<()> {
    session
        .storage()
        .put(path, body)
        .await?
        .error_for_status()?;
    Ok(())
}

/// A post version path dated now, as pubky-app mints them.
fn post_path() -> String {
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
    format!("/pub/social/v1/posts/{id}/{id}.json")
}

fn post(parent: Option<String>) -> String {
    let mut post = serde_json::json!({"content": "hi", "kind": "note"});
    if let Some(parent) = parent {
        post["parent"] = parent.into();
    }
    post.to_string()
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

async fn holds(files: &SessionFiles, seed: &str, path: &str) -> bool {
    let (index, _) = UserIndex::load(files, seed).await;
    index
        .scopes
        .values()
        .flatten()
        .flat_map(|run| &run.entries)
        .any(|entry| entry.path() == path)
}

#[tokio_shared_rt::test(shared)]
async fn a_reply_from_two_hops_out_reaches_the_users_folder_within_seconds() -> anyhow::Result<()> {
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
    let (seed, ann, carl) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
    // The user follows Ann, who follows Carl: Carl is two hops out.
    put(
        &sessions[0],
        &format!("{FOLLOWS_PREFIX}{ann}.json"),
        "{}".into(),
    )
    .await?;
    put(
        &sessions[1],
        &format!("{FOLLOWS_PREFIX}{carl}.json"),
        "{}".into(),
    )
    .await?;
    let own = post_path();
    put(&sessions[0], &own, post(None)).await?;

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
    let hot = full_path(&hot_path(&folder_of(&SOCIAL_GROUPS)));
    until("the first fold", Duration::from_secs(30), || {
        let files = files.clone();
        let hot = hot.clone();
        async move { files.read(&hot).await.ok().flatten().is_some() }
    })
    .await;
    // Carl read and no write of the user's folder running or due soon: only the reply's body check can make one.
    until("startup to settle", Duration::from_secs(30), || {
        let settled =
            !indexing.reader.reading_fails(&carl) && !indexing.scheduler.writing_soon(&seed);
        async move { settled }
    })
    .await;

    // Carl replies to the user's post.
    let reply = post_path();
    put(
        &sessions[2],
        &reply,
        post(Some(format!("pubky://{seed}{own}"))),
    )
    .await?;
    let written = Instant::now();
    until(
        "Carl's reply in the folder",
        Duration::from_secs(15),
        || {
            let files = files.clone();
            let (seed, reply) = (seed.clone(), reply.clone());
            async move { holds(&files, &seed, &reply).await }
        },
    )
    .await;
    eprintln!("the reply reached the folder in {:?}", written.elapsed());

    stop.send(true)?;
    running.await?;
    Ok(())
}
