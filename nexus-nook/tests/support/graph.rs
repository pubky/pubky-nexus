//! The Stage 2 and 3 checks' shared setup: a small social graph on the static testnet, and what the Nook holds of a
//! seed, in the form pubky-app's side of each check reads.
#![allow(dead_code)]

use std::collections::BTreeMap;

use nexus_nook::index::merge::coverage_of_runs;
use nexus_nook::index::{short_hash, Entry};
use nexus_nook::store::IndexStore;
use pubky::{ClientId, Keypair, Pubky, PubkySession, PublicKey};
use pubky_social_specs::traits::{HasIdPath, HasPath, HashId};
use pubky_social_specs::{
    validate_timestamp_id_format, PubkySocialFollow, PubkySocialPost, PubkySocialPostKind,
    PubkySocialTag, PubkySocialUser, Root,
};
use serde_json::{json, Value};

pub const DAY_MICROS: u64 = 86_400_000_000;

/// A timestamp id for `micros`: its 64 bits in 13 Crockford base32 digits, the 65th bit unset.
pub fn timestamp_id(micros: u64) -> String {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let bits = u128::from(micros) << 1;
    let id: String = (0..13)
        .rev()
        .map(|i| DIGITS[((bits >> (5 * i)) & 31) as usize] as char)
        .collect();
    assert_eq!(validate_timestamp_id_format(&id), Ok(micros as i64), "{id}");
    id
}

pub fn now_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64
}

pub async fn put(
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

pub async fn delete(session: &PubkySession, path: &str) -> anyhow::Result<()> {
    session.storage().delete(path).await?.error_for_status()?;
    Ok(())
}

pub fn follow_path(followee: &str) -> String {
    PubkySocialFollow::create_path(followee)
}

/// Posts `name` writes, oldest first as a person would: one 40 days old (outside the window), one 2 days old, one
/// edited, one deleted; and a tag on their 2-day-old post.
pub async fn write_activity(
    session: &PubkySession,
    author: &str,
    name: &str,
) -> anyhow::Result<String> {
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
    Ok(PubkySocialPost::create_path(&recent))
}

/// The graph both checks read: S follows A and B; A follows C; B follows C, follows D and unfollows them, then follows
/// F; C follows E. With 2 hops the circle is S, A, B, C, F: D was unfollowed, E is 3 hops out. Each writes a profile
/// and [`write_activity`]. Returns each name's key and session, and each one's 2-day-old post.
pub async fn seed_graph(
    pubky: &Pubky,
    homeserver: &PublicKey,
    client_id: &ClientId,
    label: &str,
) -> anyhow::Result<(
    BTreeMap<&'static str, String>,
    BTreeMap<&'static str, PubkySession>,
    BTreeMap<&'static str, String>,
)> {
    // S follows A and B; A follows C; B follows C, follows D and unfollows them, then follows F; C follows E.
    // With 2 hops the circle is S, A, B, C, F: D was unfollowed, E is 3 hops out.
    let names: [&'static str; 7] = ["S", "A", "B", "C", "D", "E", "F"];
    let mut sessions = BTreeMap::new();
    let mut keys = BTreeMap::new();
    for name in names {
        let signer = pubky.signer(Keypair::random());
        signer.signup(homeserver, None).await?;
        keys.insert(name, signer.public_key().z32());
        sessions.insert(name, signer.signin(client_id.clone()).await?);
    }
    for name in names {
        let profile = PubkySocialUser::new(format!("{label} {name}"), None, None, None, None);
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
    let mut recent = BTreeMap::new();
    for name in names {
        recent.insert(
            name,
            write_activity(&sessions[name], &keys[name], name).await?,
        );
    }
    Ok((keys, sessions, recent))
}

/// What the Nook holds of `seed`: members, and per scope its coverage and, per path, the entry with the highest cursor.
pub fn dump(store: &IndexStore, seed: &str) -> Value {
    let loaded = store.get(seed).expect("the seed's index is held");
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
}
