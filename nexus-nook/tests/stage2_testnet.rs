//! Stage 2 check, Nook side: on the static testnet (fixed ports, so pubky-app's crawler can reach it), seeds a small
//! social graph, reads it with the Nook's reader for one seed, and saves what the Nook holds, for pubky-app's
//! `stage2.test.ts` to compare with what its own crawler builds for the same seed. Ignored: run it by hand with
//!
//! ```text
//! NOOK_STAGE2_DIR=<dir> cargo nextest run -p nexus-nook --test stage2_testnet --run-ignored only
//! ```
//!
//! It writes `<dir>/seed.json` (who is who) and `<dir>/nook.json` (members; per scope its coverage and, per path, the
//! entry with the highest cursor), then keeps the testnet up until `<dir>/done` exists. Needs the Postgres named by
//! `TEST_PUBKY_CONNECTION_STRING`, and ports 6881, 6286-6288 and 15411-15412 free.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nexus_hs_reader::homeserver::PubkyHomeserverClient;
use nexus_nook::index::merge::coverage_of_runs;
use nexus_nook::index::{short_hash, Entry};
use nexus_nook::reader::{NookReader, ReaderOptions};
use nexus_nook::store::UserIndex;
use pubky::{ClientId, Keypair, PubkySession};
use pubky_social_specs::traits::{HasIdPath, HasPath, HashId};
use pubky_social_specs::{
    validate_timestamp_id_format, PubkySocialFollow, PubkySocialPost, PubkySocialPostKind,
    PubkySocialTag, PubkySocialUser, Root,
};
use pubky_testnet::StaticTestnet;
use serde_json::{json, Value};
use tokio::sync::watch;

const DAY_MICROS: u64 = 86_400_000_000;

/// A timestamp id for `micros`: its 64 bits in 13 Crockford base32 digits, the 65th bit unset.
fn timestamp_id(micros: u64) -> String {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let bits = u128::from(micros) << 1;
    let id: String = (0..13)
        .rev()
        .map(|i| DIGITS[((bits >> (5 * i)) & 31) as usize] as char)
        .collect();
    assert_eq!(validate_timestamp_id_format(&id), Ok(micros as i64), "{id}");
    id
}

fn now_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64
}

async fn put(
    session: &PubkySession,
    path: &str,
    body: &impl serde::Serialize,
) -> anyhow::Result<()> {
    session
        .storage()
        .put(path, serde_json::to_vec(body)?)
        .await?
        .error_for_status()?;
    Ok(())
}

async fn delete(session: &PubkySession, path: &str) -> anyhow::Result<()> {
    session.storage().delete(path).await?.error_for_status()?;
    Ok(())
}

fn follow_path(followee: &str) -> String {
    PubkySocialFollow::create_path(followee)
}

/// Posts `name` writes, oldest first as a person would: one 40 days old (outside the window), one 2 days old, one
/// edited, one deleted; and a tag on their 2-day-old post.
async fn write_activity(session: &PubkySession, author: &str, name: &str) -> anyhow::Result<()> {
    let post = |content: &str| {
        PubkySocialPost::new(
            content.into(),
            PubkySocialPostKind::Note,
            None,
            None,
            Vec::new(),
        )
    };
    let now = now_micros();
    let old = timestamp_id(now - 40 * DAY_MICROS);
    let recent = timestamp_id(now - 2 * DAY_MICROS);
    let edited = timestamp_id(now - DAY_MICROS);
    let edit = timestamp_id(now - DAY_MICROS / 2);
    let gone = timestamp_id(now - DAY_MICROS / 4);

    put(
        session,
        &PubkySocialPost::create_path(&old),
        &post(&format!("{name}: old")),
    )
    .await?;
    put(
        session,
        &PubkySocialPost::create_path(&recent),
        &post(&format!("{name}: recent")),
    )
    .await?;
    put(
        session,
        &PubkySocialPost::create_path(&edited),
        &post(&format!("{name}: first")),
    )
    .await?;
    let edit_path = PubkySocialPost::create_path_in(Root::Pub, &edited, &edit, None);
    put(session, &edit_path, &post(&format!("{name}: edited"))).await?;
    let gone_path = PubkySocialPost::create_path(&gone);
    put(session, &gone_path, &post(&format!("{name}: gone"))).await?;
    delete(session, &gone_path).await?;

    let target = format!("pubky://{author}{}", PubkySocialPost::create_path(&recent));
    let tag = PubkySocialTag::new(target, "stage2".into());
    put(
        session,
        &PubkySocialTag::create_path(&tag.create_id()),
        &tag,
    )
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "run by hand for the Stage 2 check, with NOOK_STAGE2_DIR"]
async fn stage2_reads_a_seed_for_comparison_with_pubky_app() -> anyhow::Result<()> {
    let dir =
        PathBuf::from(std::env::var("NOOK_STAGE2_DIR").expect("NOOK_STAGE2_DIR names a directory"));
    std::fs::create_dir_all(&dir)?;
    let _ = std::fs::remove_file(dir.join("done"));

    let testnet = StaticTestnet::start().await?;
    let homeserver = testnet.homeserver_app().public_key();
    let hs = homeserver.z32();
    let pubky = testnet.sdk()?;
    let client_id = ClientId::new("nexus-nook.stage2").expect("static client id is valid");

    // S follows A and B; A follows C; B follows C, follows D and unfollows them, then follows F; C follows E.
    // With 2 hops the circle is S, A, B, C, F: D was unfollowed, E is 3 hops out.
    let names = ["S", "A", "B", "C", "D", "E", "F"];
    let mut sessions = BTreeMap::new();
    let mut keys = BTreeMap::new();
    for name in names {
        let signer = pubky.signer(Keypair::random());
        signer.signup(&homeserver, None).await?;
        keys.insert(name, signer.public_key().z32());
        sessions.insert(name, signer.signin(client_id.clone()).await?);
    }
    for name in names {
        let profile = PubkySocialUser::new(format!("Stage 2 {name}"), None, None, None, None);
        put(&sessions[name], &PubkySocialUser::create_path(), &profile).await?;
    }
    let follows = [
        ("S", "A"),
        ("S", "B"),
        ("A", "C"),
        ("B", "C"),
        ("B", "D"),
        ("C", "E"),
    ];
    for (from, to) in follows {
        put(
            &sessions[from],
            &follow_path(&keys[to]),
            &PubkySocialFollow::new(),
        )
        .await?;
    }
    delete(&sessions["B"], &follow_path(&keys["D"])).await?;
    put(
        &sessions["B"],
        &follow_path(&keys["F"]),
        &PubkySocialFollow::new(),
    )
    .await?;
    for name in names {
        write_activity(&sessions[name], &keys[name], name).await?;
    }

    std::fs::write(
        dir.join("seed.json"),
        serde_json::to_vec_pretty(&json!({
            "seed": keys["S"],
            "homeserver": hs,
            "hops": 2,
            "window_days": 30,
            "users": keys,
        }))?,
    )?;

    let client = Arc::new(PubkyHomeserverClient::new(
        Arc::new(pubky.clone()),
        1024 * 1024,
    ));
    let reader = NookReader::new(client, ReaderOptions::default(), 2);
    reader.add_user(UserIndex::empty(&keys["S"])).await;
    let (_stop, shutdown) = watch::channel(false);
    for _ in 0..3 {
        let outcomes = reader.round(&shutdown).await;
        assert!(outcomes.values().all(Result::is_ok), "{outcomes:?}");
    }

    let dump = reader.with_store(|store| {
        let loaded = store.get(&keys["S"]).expect("the seed's index is held");
        let members: BTreeMap<&String, &u64> = loaded.circle.iter().collect();
        let scopes: Vec<Value> = loaded
            .index
            .scopes
            .iter()
            .map(|(key, runs)| {
                let coverage: Vec<[u64; 2]> = coverage_of_runs(runs)
                    .unwrap_or_default()
                    .iter()
                    .map(|range| [range.tail.0, range.head.0])
                    .collect();
                let mut last: BTreeMap<&str, &Entry> = BTreeMap::new();
                for entry in runs.iter().flat_map(|run| &run.entries) {
                    if last
                        .get(entry.path())
                        .is_none_or(|known| entry.cursor() > known.cursor())
                    {
                        last.insert(entry.path(), entry);
                    }
                }
                let entries: Vec<Value> = last
                    .values()
                    .map(|entry| match entry {
                        Entry::Record { path, cursor, hash } => json!({
                            "path": path,
                            "cursor": cursor.0,
                            "kind": "record",
                            "hash": hash.as_deref().map(short_hash),
                        }),
                        Entry::Tombstone { path, cursor } => json!({
                            "path": path,
                            "cursor": cursor.0,
                            "kind": "tombstone",
                        }),
                    })
                    .collect();
                json!({
                    "author": key.author,
                    "homeserver": key.homeserver,
                    "group": key.group,
                    "coverage": coverage,
                    "entries": entries,
                })
            })
            .collect();
        json!({ "members": members, "scopes": scopes })
    });
    std::fs::write(dir.join("nook.json"), serde_json::to_vec_pretty(&dump)?)?;
    eprintln!(
        "Stage 2: wrote {}; waiting for {}",
        dir.join("nook.json").display(),
        dir.join("done").display()
    );

    // Keep the testnet up for pubky-app's crawler.
    for _ in 0..1800 {
        if dir.join("done").exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    panic!("pubky-app's side did not finish within 30 minutes");
}
