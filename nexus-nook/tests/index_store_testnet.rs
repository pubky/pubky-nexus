//! N4 on a testnet homeserver: users' saved indexes load through their sessions, give the right circles and reverse
//! map, and a missing or partial folder still loads. Needs the Postgres named by `TEST_PUBKY_CONNECTION_STRING`.

use nexus_nook::index::layout::{delta_path, folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::index::{encode, Cursor, Entry, Folded, IndexFile, Pack, Part, Run};
use nexus_nook::store::{IndexStore, SessionFiles, UserIndex, FOLLOWS_PREFIX};
use pubky::{ClientId, Keypair, PubkySession};
use pubky_testnet::Testnet;

fn follow(followee: &str, cursor: u64) -> Entry {
    Entry::Record {
        path: format!("{FOLLOWS_PREFIX}{followee}.json"),
        cursor: Cursor(cursor),
        hash: None,
    }
}

fn graph(author: &str, hs: &str, tail: u64, head: u64, entries: Vec<Entry>) -> Run {
    Run {
        author: author.into(),
        homeserver: hs.into(),
        group: "graph".into(),
        tail: Cursor(tail),
        head: Cursor(head),
        entries,
    }
}

fn file(seed: &str, part: Part, writer: &str, runs: Vec<Run>) -> IndexFile {
    IndexFile {
        part,
        writer: writer.into(),
        written_at: 1_765_000_000_000,
        seed: seed.into(),
        hops: 2,
        window_days: 30.0,
        members: vec![],
        homeservers: vec![],
        runs,
    }
}

async fn put(session: &PubkySession, path: &str, file: &IndexFile) -> anyhow::Result<()> {
    session
        .storage()
        .put(path, encode(file)?)
        .await?
        .error_for_status()?;
    Ok(())
}

#[tokio_shared_rt::test(shared)]
async fn loads_circles_and_the_reverse_map_through_sessions() -> anyhow::Result<()> {
    let mut testnet = Testnet::new_unseeded().await?;
    let homeserver = testnet.create_random_homeserver().await?.public_key();
    let hs = homeserver.z32();
    let pubky = testnet.sdk()?;
    let client = ClientId::new("nexus-nook.test").expect("static client id is valid");
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let signer = pubky.signer(Keypair::random());
        signer.signup(&homeserver, None).await?;
        sessions.push(signer.signin(client.clone()).await?);
    }
    let [alice, frank, newcomer] = [0, 1, 2].map(|i| sessions[i].info().public_key().z32());
    let (bob, carol, dave) = [(); 3].map(|_| Keypair::random().public_key().z32()).into();
    let folder = folder_of(&SOCIAL_GROUPS);

    // Alice: hot names a pack that was never written; a delta adds a follow; a file in a folder under d/ is no delta.
    let hot = Part::Hot {
        shards: 4,
        folded: vec![Folded {
            writer: "app".into(),
            gen: 1,
        }],
        packs: vec![Pack {
            bucket: 3,
            bytes: 10,
            authors: 1,
            written_at: 1,
        }],
        cut: vec![],
    };
    put(
        &sessions[0],
        &full_path(&hot_path(&folder)),
        &file(
            &alice,
            hot,
            "app",
            vec![
                graph(&alice, &hs, 0, 10, vec![follow(&bob, 4)]),
                graph(&bob, &hs, 0, 10, vec![follow(&carol, 6)]),
                graph(&carol, &hs, 0, 10, vec![follow(&dave, 7)]),
            ],
        ),
    )
    .await?;
    let mut followed = vec![follow(&frank, 11), follow(&newcomer, 12)];
    followed.sort_by(|a, b| nexus_nook::index::compare_paths(a.path(), b.path()));
    put(
        &sessions[0],
        &full_path(&delta_path(&folder, "nook-test")),
        &file(
            &alice,
            Part::Delta { gen: 1, base: 1 },
            "nook-test",
            vec![graph(&alice, &hs, 10, 12, followed)],
        ),
    )
    .await?;
    put(
        &sessions[0],
        &full_path(&format!("{folder}d/old/nook-test")),
        &file(&alice, Part::Delta { gen: 1, base: 0 }, "nook-test", vec![]),
    )
    .await?;
    // Frank: only a delta, no hot.
    put(
        &sessions[1],
        &full_path(&delta_path(&folder, "phone")),
        &file(
            &frank,
            Part::Delta { gen: 1, base: 0 },
            "phone",
            vec![graph(&frank, &hs, 0, 3, vec![follow(&carol, 2)])],
        ),
    )
    .await?;

    let mut store = IndexStore::new(2);
    let mut reports = Vec::new();
    for session in sessions {
        let seed = session.info().public_key().z32();
        let (index, report) = UserIndex::load(&SessionFiles::new(session), &seed).await;
        reports.push(report);
        store.insert(index);
    }

    assert_eq!(reports[0].applied.len(), 2, "{:?}", reports[0]);
    assert!(
        reports
            .iter()
            .all(|r| r.refused.is_empty() && r.pending.is_empty()),
        "{reports:?}"
    );
    assert_eq!(reports[1].applied.len(), 1);
    assert!(reports[2].applied.is_empty());

    let alice_circle = &store.get(&alice).unwrap().circle;
    let hop = |user: &str| alice_circle.get(user).copied();
    assert_eq!(
        [
            hop(&alice),
            hop(&bob),
            hop(&frank),
            hop(&newcomer),
            hop(&carol),
            hop(&dave)
        ],
        [Some(0), Some(1), Some(1), Some(1), Some(2), None]
    );
    assert_eq!(
        store.get(&newcomer).unwrap().index,
        UserIndex::empty(&newcomer)
    );

    let users_of = |person: &str| {
        store
            .users_of(person)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let mut alice_and_frank = vec![alice.clone(), frank.clone()];
    alice_and_frank.sort();
    assert_eq!(users_of(&carol), alice_and_frank);
    let mut alice_and_newcomer = vec![alice.clone(), newcomer.clone()];
    alice_and_newcomer.sort();
    assert_eq!(users_of(&newcomer), alice_and_newcomer);
    assert_eq!(users_of(&bob), [alice.as_str()]);
    assert!(users_of(&dave).is_empty());
    Ok(())
}
