//! N6 on a testnet homeserver: the reader reads a seed's circle, the writer saves it into the seed's storage through
//! their session under the homeserver's write locks, and the folder loads back to what the reader holds.
//! Needs the Postgres named by `TEST_PUBKY_CONNECTION_STRING`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use nexus_hs_reader::homeserver::PubkyHomeserverClient;
use nexus_nook::index::layout::{folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::index::{decode, Part};
use nexus_nook::reader::{NookReader, ReaderOptions};
use nexus_nook::store::{IndexFiles, IndexWrites, SessionFiles, UserIndex, FOLLOWS_PREFIX};
use nexus_nook::writer::{Flushed, IndexSource, Writer, WriterOptions};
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

/// Per scope, the entries as (path, cursor).
fn entries(
    scopes: &BTreeMap<nexus_nook::store::ScopeKey, Vec<nexus_nook::index::Run>>,
) -> BTreeMap<String, Vec<(String, u64)>> {
    scopes
        .iter()
        .map(|(key, runs)| {
            let mut all: Vec<(String, u64)> = runs
                .iter()
                .flat_map(|run| &run.entries)
                .map(|entry| (entry.path().to_owned(), entry.cursor().0))
                .collect();
            all.sort();
            (format!("{} {}", key.author, key.group), all)
        })
        .collect()
}

#[tokio_shared_rt::test(shared)]
async fn saves_a_seeds_index_into_their_storage() -> anyhow::Result<()> {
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
    let (seed, ann) = (&ids[0], &ids[1]);
    put(&sessions[0], &format!("{FOLLOWS_PREFIX}{ann}.json")).await?;
    put(&sessions[1], "/pub/social/v1/profile.json").await?;
    put(&sessions[1], "/pub/social/v1/tags/TAGID0000004").await?;

    let client = Arc::new(PubkyHomeserverClient::new(
        Arc::new(pubky.clone()),
        1024 * 1024,
    ));
    let reader = NookReader::new(client, ReaderOptions::default(), 2);
    reader.add_user(UserIndex::empty(seed)).await;
    let (_stop, shutdown) = watch::channel(false);
    reader.round(&shutdown).await;

    let files = SessionFiles::new(sessions[0].clone());
    let writer = Writer::new(
        "nook-test",
        WriterOptions {
            lock_refresh: Duration::from_millis(200),
            ..WriterOptions::default()
        },
    );
    let mut state = writer.recover(&files, seed).await?;
    let flushed = writer
        .flush(&files, &reader, seed, &mut state, true, 1_000)
        .await?;
    assert_eq!(flushed, Flushed::Folded, "a folder with no hot is folded");

    let hot = full_path(&hot_path(&folder_of(&SOCIAL_GROUPS)));
    let file = decode(&files.read(&hot).await?.expect("hot was written"))?;
    assert!(matches!(file.part, Part::Hot { shards: 0, .. }));
    let row = &file.homeservers[0];
    assert!(row.epoch.starts_with('c'), "{row:?}");
    assert!(
        row.mark.is_some(),
        "the highest event read marks the homeserver"
    );

    let (loaded, report) = UserIndex::load(&files, seed).await;
    assert!(report.refused.is_empty(), "{report:?}");
    let held = reader.snapshot(seed).expect("the seed is held").scopes;
    assert_eq!(entries(&loaded.scopes), entries(&held));

    // While a phone folds, the Nook writes its delta instead; then it folds again.
    let phone = files.lock(&hot, Duration::from_secs(30)).await?;
    put(&sessions[1], "/pub/social/v1/tags/TAGID0000005").await?;
    // Ann read nothing new after her catch-up, so she counts as quiet for a round or two.
    let tagged = |reader: &NookReader| {
        reader.snapshot(seed).is_some_and(|snap| {
            snap.scopes
                .values()
                .flatten()
                .flat_map(|run| &run.entries)
                .any(|entry| entry.path().ends_with("TAGID0000005"))
        })
    };
    for _ in 0..10 {
        if tagged(&reader) {
            break;
        }
        reader.round(&shutdown).await;
    }
    assert!(tagged(&reader), "the new tag was read");
    let flushed = writer
        .flush(&files, &reader, seed, &mut state, true, 2_000)
        .await?;
    assert_eq!(flushed, Flushed::Delta);
    files.unlock(&phone).await?;
    let day = 24 * 60 * 60 * 1000;
    let flushed = writer
        .flush(&files, &reader, seed, &mut state, true, 2_000 + day)
        .await?;
    assert_eq!(flushed, Flushed::Folded);
    let (loaded, _) = UserIndex::load(&files, seed).await;
    let held = reader.snapshot(seed).expect("the seed is held").scopes;
    assert_eq!(entries(&loaded.scopes), entries(&held));
    Ok(())
}
