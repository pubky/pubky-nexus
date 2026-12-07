//! Stage 1 end to end: v6 files both ways through a real homeserver from the pinned `nook-hs` SDK. A file pubky-app
//! wrote is stored in a user's index folder and the Nook reads it back; a delta the Nook writes is stored and read back
//! byte for byte. With `NOOK_TESTNET_OUT=<dir>` the bytes read back are saved for pubky-app's `crosscheck.test.ts`
//! (`NOOK_RUST_FILES=<dir>`). Needs the Postgres named by `TEST_PUBKY_CONNECTION_STRING`.

use std::io::Read;
use std::path::Path;

use flate2::read::GzDecoder;
use nexus_nook::index::layout::{delta_path, folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::index::{decode, encode, Cursor, Entry, IndexFile, Member, Part, Run};
use pubky::{ClientId, Keypair, PubkySession};
use pubky_testnet::Testnet;

fn gunzip(bytes: &[u8]) -> String {
    let mut out = String::new();
    GzDecoder::new(bytes).read_to_string(&mut out).unwrap();
    out
}

async fn put(session: &PubkySession, path: &str, bytes: Vec<u8>) -> anyhow::Result<()> {
    session
        .storage()
        .put(path, bytes)
        .await?
        .error_for_status()?;
    Ok(())
}

async fn get(session: &PubkySession, path: &str) -> anyhow::Result<Vec<u8>> {
    let response = session.storage().get(path).await?.error_for_status()?;
    Ok(response.bytes().await?.to_vec())
}

#[tokio_shared_rt::test(shared)]
async fn speaks_v6_both_ways_through_a_testnet_homeserver() -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let pubky = testnet.sdk()?;
    let signer = pubky.signer(Keypair::random());
    signer.signup(&homeserver, None).await?;
    let session = signer
        .signin(ClientId::new("nexus-nook.test").expect("static client id is valid"))
        .await?;
    let user = session.info().public_key().z32();
    let folder = folder_of(&SOCIAL_GROUPS);

    // pubky-app -> Nook: a file pubky-app's encoder wrote, stored as `hot`, reads back as the app reads it.
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app-v6");
    let app_bytes = std::fs::read(fixtures.join("case-01.gz"))?;
    let hot = full_path(&hot_path(&folder));
    put(&session, &hot, app_bytes.clone()).await?;
    let stored = get(&session, &hot).await?;
    assert_eq!(stored, app_bytes);
    let from_app = decode(&stored)?;
    assert_eq!(
        gunzip(&encode(&from_app)?),
        std::fs::read_to_string(fixtures.join("case-01.json"))?
    );

    // Nook -> pubky-app: the Nook's delta for this user, stored and read back unchanged.
    let delta = IndexFile {
        part: Part::Delta { gen: 1, base: 0 },
        writer: "nook-test".into(),
        written_at: 1_765_000_000_000,
        seed: user.clone(),
        hops: 2,
        window_days: 30.0,
        members: vec![Member {
            user: user.clone(),
            hop: 0,
            resolved: None,
        }],
        homeservers: vec![],
        runs: vec![Run {
            author: user.clone(),
            homeserver: homeserver.z32(),
            group: "graph".into(),
            tail: Cursor(0),
            head: Cursor(7),
            entries: vec![
                Entry::Record {
                    path: format!("/pub/social/v1/follows/{}.json", homeserver.z32()),
                    cursor: Cursor(5),
                    hash: Some("AQIDBAUGBwgJCgsMDQ4PEA==".into()),
                },
                Entry::Tombstone {
                    path: "/pub/social/v1/profile.json".into(),
                    cursor: Cursor(7),
                },
            ],
        }],
    };
    let nook_bytes = encode(&delta)?;
    let path = full_path(&delta_path(&folder, "nook-test"));
    put(&session, &path, nook_bytes.clone()).await?;
    let stored = get(&session, &path).await?;
    assert_eq!(stored, nook_bytes);
    assert_eq!(decode(&stored)?, delta);

    if let Ok(dir) = std::env::var("NOOK_TESTNET_OUT") {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(Path::new(&dir).join("testnet-delta.gz"), &stored)?;
    }
    Ok(())
}
