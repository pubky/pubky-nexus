//! N7c on a testnet homeserver: when someone the user follows replies to the post of someone in no circle, the Nook
//! reads that post and its author's profile and saves them in the user's folder as pubky-app's leaf scopes, with the
//! author left out of the members. Needs the Postgres named by `TEST_PUBKY_CONNECTION_STRING`.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nexus_nook::index::decode;
use nexus_nook::index::layout::{folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::store::{IndexFiles, IndexWrites, SessionFiles, UserIndex, FOLLOWS_PREFIX};
use nexus_nook::Indexing;
use pubky::{ClientId, Keypair, PubkySession};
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

#[tokio_shared_rt::test(shared)]
async fn a_followed_reply_to_an_outsider_saves_their_post_as_a_leaf() -> anyhow::Result<()> {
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
    let (seed, bob, olga) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
    // The user follows Bob; nobody follows Olga.
    put(
        &sessions[0],
        &format!("{FOLLOWS_PREFIX}{bob}.json"),
        "{}".into(),
    )
    .await?;
    put(&sessions[2], PROFILE, r#"{"name":"Olga"}"#.into()).await?;
    let olgas = post_id();
    put(
        &sessions[2],
        &version_path(&olgas),
        r#"{"content":"hello","kind":"short"}"#.into(),
    )
    .await?;

    let (mut reader_options, schedule_options) = Indexing::options();
    reader_options.leaves = true;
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
    until("Bob to be read", Duration::from_secs(30), || {
        let read = !indexing.reader.reading_fails(&bob);
        async move { read }
    })
    .await;

    // Bob replies to Olga's post.
    let reply = post_id();
    put(
        &sessions[1],
        &version_path(&reply),
        serde_json::json!({"content": "hi", "kind": "short", "parent": post_uri_builder(olga.clone(), olgas.clone())})
            .to_string(),
    )
    .await?;
    let written = Instant::now();
    let group = format!("post:{olgas}");
    until("Olga's post as a leaf", Duration::from_secs(20), || {
        let files = files.clone();
        let (seed, olga, group, path) = (
            seed.clone(),
            olga.clone(),
            group.clone(),
            version_path(&olgas),
        );
        async move { holds(&files, &seed, &olga, &group, &path).await }
    })
    .await;
    eprintln!("the leaf reached the folder in {:?}", written.elapsed());
    until("Olga's profile as a leaf", Duration::from_secs(10), || {
        let files = files.clone();
        let (seed, olga) = (seed.clone(), olga.clone());
        async move { holds(&files, &seed, &olga, "profile", PROFILE).await }
    })
    .await;

    // Olga is no member of any file the Nook wrote.
    let listed = files
        .list_all(&full_path(&folder_of(&SOCIAL_GROUPS)))
        .await?;
    for path in listed {
        let Some(bytes) = files.read(&path).await? else {
            continue;
        };
        let file = decode(&bytes)?;
        assert!(
            file.members.iter().all(|member| member.user != olga),
            "{path} names Olga as a member"
        );
    }

    stop.send(true)?;
    running.await?;
    Ok(())
}
