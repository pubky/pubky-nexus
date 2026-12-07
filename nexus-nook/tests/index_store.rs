//! Loading users' saved indexes from folders in memory: any subset of files loads, bad files are refused whole, and
//! circles and the reverse map follow the follow records.

use std::collections::BTreeMap;

use async_trait::async_trait;
use nexus_nook::index::layout::{
    delta_path, folder_of, full_path, hot_path, pack_path, SOCIAL_GROUPS,
};
use nexus_nook::index::{
    encode, Cursor, Entry, Folded, IndexFile, Member, Pack, Part, Resolved, Run,
};
use nexus_nook::store::{IndexFiles, IndexStore, MemoryFiles, UserIndex, FOLLOWS_PREFIX};
use pubky::Keypair;

fn key() -> String {
    Keypair::random().public_key().z32()
}

fn folder() -> String {
    folder_of(&SOCIAL_GROUPS)
}

fn hot() -> String {
    full_path(&hot_path(&folder()))
}

fn delta(writer: &str) -> String {
    full_path(&delta_path(&folder(), writer))
}

fn follow(followee: &str, cursor: u64) -> Entry {
    Entry::Record {
        path: format!("{FOLLOWS_PREFIX}{followee}.json"),
        cursor: Cursor(cursor),
        hash: None,
    }
}

fn unfollow(followee: &str, cursor: u64) -> Entry {
    Entry::Tombstone {
        path: format!("{FOLLOWS_PREFIX}{followee}.json"),
        cursor: Cursor(cursor),
    }
}

/// A graph run of `author` on homeserver `hs` over `(tail, head]`, its entries put in path order.
fn graph(author: &str, hs: &str, tail: u64, head: u64, mut entries: Vec<Entry>) -> Run {
    entries.sort_by(|a, b| nexus_nook::index::compare_paths(a.path(), b.path()));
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

fn hot_part(shards: u64, packs: &[u64]) -> Part {
    Part::Hot {
        shards,
        folded: vec![Folded {
            writer: "app".into(),
            gen: 1,
        }],
        packs: packs
            .iter()
            .map(|&bucket| Pack {
                bucket,
                bytes: 100,
                authors: 1,
                written_at: 1,
            })
            .collect(),
        cut: vec![],
    }
}

fn delta_part() -> Part {
    Part::Delta { gen: 1, base: 1 }
}

fn put(files: &MemoryFiles, path: &str, file: &IndexFile) {
    files.put(path, encode(file).unwrap());
}

/// The people of a circle by hop.
fn by_hop(circle: &BTreeMap<String, u64>) -> BTreeMap<u64, Vec<String>> {
    let mut hops: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    for (user, hop) in circle {
        hops.entry(*hop).or_default().push(user.clone());
    }
    for users in hops.values_mut() {
        users.sort();
    }
    hops
}

fn sorted(mut users: Vec<String>) -> Vec<String> {
    users.sort();
    users
}

#[tokio::test]
async fn loads_an_empty_index_for_a_new_user() {
    let seed = key();
    let (index, report) = UserIndex::load(&MemoryFiles::default(), &seed).await;
    assert_eq!(index, UserIndex::empty(&seed));
    assert_eq!(report, Default::default());
    assert_eq!(index.circle(2), BTreeMap::from([(seed, 0)]));
}

#[tokio::test]
async fn merges_hot_packs_and_deltas_into_one_index_and_circle() {
    let (seed, hs) = (key(), key());
    let (b, c, d, e) = (key(), key(), key(), key());
    let files = MemoryFiles::default();
    put(
        &files,
        &hot(),
        &file(
            &seed,
            hot_part(4, &[1]),
            "app",
            vec![graph(&seed, &hs, 0, 10, vec![follow(&b, 3)])],
        ),
    );
    put(
        &files,
        &full_path(&pack_path(&folder(), 4, 1)),
        &file(
            &seed,
            Part::Pack {
                shards: 4,
                bucket: 1,
            },
            "app",
            vec![graph(&b, &hs, 0, 20, vec![follow(&c, 4)])],
        ),
    );
    put(
        &files,
        &delta("nook-1"),
        &file(
            &seed,
            delta_part(),
            "nook-1",
            vec![
                graph(&c, &hs, 0, 30, vec![follow(&d, 25)]),
                // The seed's run continues where hot's ends.
                graph(&seed, &hs, 10, 15, vec![follow(&e, 12)]),
            ],
        ),
    );

    let (index, report) = UserIndex::load(&files, &seed).await;
    assert_eq!(report.applied.len(), 3, "{report:?}");
    assert!(
        report.refused.is_empty() && report.pending.is_empty(),
        "{report:?}"
    );
    assert_eq!(index.follows_of(&seed), sorted(vec![b.clone(), e.clone()]));

    let hops = by_hop(&index.circle(2));
    assert_eq!(hops[&0], [seed.as_str()]);
    assert_eq!(hops[&1], sorted(vec![b.clone(), e.clone()]));
    assert_eq!(hops[&2], [c.as_str()]);
    assert!(
        !index.circle(2).contains_key(&d),
        "hop 3 is outside two hops"
    );
    assert_eq!(index.circle(3)[&d], 3);
    assert_eq!(index.circle(0), BTreeMap::from([(seed, 0)]));
}

#[tokio::test]
async fn a_later_unfollow_takes_a_person_out_of_the_circle() {
    let (seed, hs, b, c) = (key(), key(), key(), key());
    let files = MemoryFiles::default();
    put(
        &files,
        &hot(),
        &file(
            &seed,
            hot_part(0, &[]),
            "app",
            vec![graph(&seed, &hs, 0, 10, vec![follow(&b, 3), follow(&c, 4)])],
        ),
    );
    put(
        &files,
        &delta("nook-1"),
        &file(
            &seed,
            delta_part(),
            "nook-1",
            vec![graph(&seed, &hs, 10, 12, vec![unfollow(&b, 11)])],
        ),
    );
    let (index, _) = UserIndex::load(&files, &seed).await;
    assert_eq!(index.follows_of(&seed), [c]);
    assert!(!index.circle(2).contains_key(&b));
}

#[tokio::test]
async fn loads_any_subset_of_the_files() {
    let (seed, hs, b, c) = (key(), key(), key(), key());
    let files = MemoryFiles::default();
    // hot names a pack that is not there, and is itself not there in the second load.
    put(
        &files,
        &hot(),
        &file(
            &seed,
            hot_part(4, &[2]),
            "app",
            vec![graph(&seed, &hs, 0, 10, vec![follow(&b, 3)])],
        ),
    );
    put(
        &files,
        &delta("w1"),
        &file(
            &seed,
            delta_part(),
            "w1",
            vec![graph(&b, &hs, 0, 5, vec![follow(&c, 5)])],
        ),
    );
    let (index, report) = UserIndex::load(&files, &seed).await;
    assert_eq!(report.applied.len(), 2);
    assert!(
        report.refused.is_empty() && report.pending.is_empty(),
        "{report:?}"
    );
    assert_eq!(index.circle(2)[&c], 2);

    files.remove(&hot());
    let (index, report) = UserIndex::load(&files, &seed).await;
    assert_eq!(report.applied, [delta("w1")]);
    // Without the seed's graph only the seed is in the circle; B's run is still held.
    assert_eq!(index.circle(2), BTreeMap::from([(seed.clone(), 0)]));
    assert_eq!(index.follows_of(&b), [c]);
}

#[tokio::test]
async fn refuses_bad_files_whole_and_keeps_the_rest() {
    let (seed, other, hs, b, c) = (key(), key(), key(), key(), key());
    let files = MemoryFiles::default();
    let hashed = |hash: &str| Entry::Record {
        path: format!("{FOLLOWS_PREFIX}{b}.json"),
        cursor: Cursor(3),
        hash: Some(hash.into()),
    };
    put(
        &files,
        &hot(),
        &file(
            &seed,
            hot_part(0, &[]),
            "app",
            vec![graph(&seed, &hs, 0, 10, vec![hashed("h1")])],
        ),
    );
    // Contradicts hot about the same event: refused, and its other run with it.
    put(
        &files,
        &delta("liar"),
        &file(
            &seed,
            delta_part(),
            "liar",
            vec![
                graph(&seed, &hs, 0, 10, vec![hashed("h2")]),
                graph(&b, &hs, 0, 5, vec![follow(&c, 4)]),
            ],
        ),
    );
    put(
        &files,
        &delta("stranger"),
        &file(&other, delta_part(), "stranger", vec![]),
    );
    put(
        &files,
        &delta("named"),
        &file(&seed, delta_part(), "someone-else", vec![]),
    );
    put(
        &files,
        &delta("hot"),
        &file(&seed, hot_part(0, &[]), "hot", vec![]),
    );
    let mut files_group = graph(&seed, &hs, 0, 10, vec![]);
    files_group.group = "files".into();
    put(
        &files,
        &delta("files"),
        &file(&seed, delta_part(), "files", vec![files_group]),
    );
    files.put(&delta("garbage"), b"not gzip".to_vec());
    let mut v7 = encode(&file(&seed, delta_part(), "v7", vec![])).unwrap();
    v7.clear();
    {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(&mut v7, flate2::Compression::default());
        gz.write_all(b"[7]").unwrap();
        gz.finish().unwrap();
    }
    files.put(&delta("v7"), v7);

    let (index, report) = UserIndex::load(&files, &seed).await;
    assert_eq!(report.applied, [hot()]);
    let refused: BTreeMap<String, String> = report.refused.into_iter().collect();
    let names: Vec<&str> = refused
        .keys()
        .map(|path| path.rsplit('/').next().unwrap())
        .collect();
    assert_eq!(
        names,
        ["files", "garbage", "hot", "liar", "named", "stranger", "v7"],
        "{refused:?}"
    );
    assert!(refused[&delta("liar")].contains("disagree"), "{refused:?}");
    assert!(
        refused[&delta("v7")].contains("unknown version"),
        "{refused:?}"
    );
    assert!(
        index.follows_of(&b).is_empty(),
        "the refused delta's other run stays out"
    );
    assert_eq!(index.follows_of(&seed), [b]);
}

/// Answers nothing for one path, as a homeserver that fails a request.
struct Failing<'a> {
    inner: &'a MemoryFiles,
    path: String,
}

#[async_trait]
impl IndexFiles for Failing<'_> {
    async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        if path == self.path {
            anyhow::bail!("unreachable")
        }
        self.inner.read(path).await
    }

    async fn list(&self, dir: &str) -> anyhow::Result<Vec<String>> {
        if dir == self.path {
            anyhow::bail!("unreachable")
        }
        self.inner.list(dir).await
    }
}

#[tokio::test]
async fn leaves_what_fails_for_the_next_load() {
    let (seed, hs, b) = (key(), key(), key());
    let inner = MemoryFiles::default();
    put(
        &inner,
        &hot(),
        &file(
            &seed,
            hot_part(0, &[]),
            "app",
            vec![graph(&seed, &hs, 0, 10, vec![follow(&b, 3)])],
        ),
    );
    put(
        &inner,
        &delta("w1"),
        &file(&seed, delta_part(), "w1", vec![]),
    );

    let failing = Failing {
        inner: &inner,
        path: hot(),
    };
    let (index, report) = UserIndex::load(&failing, &seed).await;
    assert_eq!(
        (report.applied, report.pending),
        (vec![delta("w1")], vec![hot()])
    );
    assert!(index.follows_of(&seed).is_empty());

    let deltas = full_path(&format!("{}d/", folder()));
    let failing = Failing {
        inner: &inner,
        path: deltas.clone(),
    };
    let (index, report) = UserIndex::load(&failing, &seed).await;
    assert_eq!(
        (report.applied, report.pending),
        (vec![hot()], vec![deltas])
    );
    assert_eq!(index.follows_of(&seed), [b]);
}

#[tokio::test]
async fn reads_a_moved_users_graph_where_they_resolve_to() {
    let (seed, old_hs, new_hs, b, c) = (key(), key(), key(), key(), key());
    let mut hot_file = file(
        &seed,
        hot_part(0, &[]),
        "app",
        vec![
            graph(&seed, &old_hs, 0, 10, vec![follow(&b, 3)]),
            graph(&seed, &new_hs, 0, 4, vec![follow(&c, 2)]),
        ],
    );
    let files = MemoryFiles::default();
    put(&files, &hot(), &hot_file);
    let (index, _) = UserIndex::load(&files, &seed).await;
    assert_eq!(
        index.graph_homeserver(&seed),
        None,
        "two homeservers and no resolution"
    );
    assert!(index.follows_of(&seed).is_empty());

    hot_file.members = vec![Member {
        user: seed.clone(),
        hop: 0,
        resolved: Some(Resolved {
            homeserver: new_hs.clone(),
            signed_at: 5,
            resolved_at: 6,
        }),
    }];
    put(&files, &hot(), &hot_file);
    let (index, _) = UserIndex::load(&files, &seed).await;
    assert_eq!(index.graph_homeserver(&seed), Some(new_hs.as_str()));
    assert_eq!(index.follows_of(&seed), [c]);
}

#[tokio::test]
async fn keeps_the_reverse_map_in_step_with_every_circle() {
    let (alice, frank, hs, bob, carol) = (key(), key(), key(), key(), key());
    let index_of = |seed: &str, runs: Vec<Run>| {
        let files = MemoryFiles::default();
        put(&files, &hot(), &file(seed, hot_part(0, &[]), "app", runs));
        let seed = seed.to_owned();
        async move { UserIndex::load(&files, &seed).await.0 }
    };
    // Alice follows Bob, who follows Carol; Frank follows Carol.
    let bob_graph = graph(&bob, &hs, 0, 10, vec![follow(&carol, 2)]);
    let alice_index = index_of(
        &alice,
        vec![
            graph(&alice, &hs, 0, 10, vec![follow(&bob, 1)]),
            bob_graph.clone(),
        ],
    )
    .await;
    let frank_index = index_of(
        &frank,
        vec![graph(&frank, &hs, 0, 10, vec![follow(&carol, 1)])],
    )
    .await;

    let mut store = IndexStore::new(2);
    store.insert(alice_index);
    store.insert(frank_index);
    let users_of = |store: &IndexStore, person: &str| {
        store
            .users_of(person)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        users_of(&store, &carol),
        sorted(vec![alice.clone(), frank.clone()])
    );
    assert_eq!(users_of(&store, &bob), [alice.as_str()]);
    assert_eq!(users_of(&store, &alice), [alice.as_str()]);
    assert_eq!(store.people().count(), 4);

    // Alice unfollows Bob: Bob and Carol leave her circle, and only Frank still has Carol.
    let alice_index = index_of(
        &alice,
        vec![
            graph(&alice, &hs, 0, 10, vec![follow(&bob, 1)]),
            graph(&alice, &hs, 10, 11, vec![unfollow(&bob, 11)]),
            bob_graph,
        ],
    )
    .await;
    store.insert(alice_index);
    assert_eq!(users_of(&store, &carol), [frank.as_str()]);
    assert!(users_of(&store, &bob).is_empty());

    store.remove(&frank);
    assert!(users_of(&store, &carol).is_empty());
    assert_eq!(store.people().collect::<Vec<_>>(), [alice.as_str()]);
}

/// A file that contradicts an event a later file superseded is still refused whole: files are checked against every
/// run applied before them, not only each path's winner.
#[tokio::test]
async fn refuses_a_file_contradicting_an_event_a_later_file_superseded() {
    let (seed, hs, b, c) = (key(), key(), key(), key());
    let files = MemoryFiles::default();
    let at = |cursor: u64, hash: &str| Entry::Record {
        path: format!("{FOLLOWS_PREFIX}{b}.json"),
        cursor: Cursor(cursor),
        hash: Some(hash.into()),
    };
    put(
        &files,
        &hot(),
        &file(
            &seed,
            hot_part(4, &[0]),
            "app",
            vec![graph(&seed, &hs, 0, 10, vec![at(3, "h1")])],
        ),
    );
    // The pack writes the path again at 8, which wins over hot's entry at 3.
    put(
        &files,
        &full_path(&pack_path(&folder(), 4, 0)),
        &file(
            &seed,
            Part::Pack {
                shards: 4,
                bucket: 0,
            },
            "app",
            vec![graph(&seed, &hs, 0, 10, vec![at(8, "h8")])],
        ),
    );
    // The delta disagrees with hot about the event at 3, and brings another scope with it.
    put(
        &files,
        &delta("liar"),
        &file(
            &seed,
            delta_part(),
            "liar",
            vec![
                graph(&seed, &hs, 0, 10, vec![at(3, "h2")]),
                graph(&b, &hs, 0, 5, vec![follow(&c, 4)]),
            ],
        ),
    );

    let (index, report) = UserIndex::load(&files, &seed).await;
    assert_eq!(
        report.applied,
        [hot(), full_path(&pack_path(&folder(), 4, 0))]
    );
    assert_eq!(report.refused.len(), 1, "{report:?}");
    assert_eq!(report.refused[0].0, delta("liar"));
    assert!(
        index.follows_of(&b).is_empty(),
        "the refused delta's other run stays out"
    );
    assert_eq!(index.follows_of(&seed), [b.as_str()]);
    // Once loaded, each scope is compacted to one run per contiguous range.
    assert_eq!(index.scopes.values().map(Vec::len).collect::<Vec<_>>(), [1]);
}

#[test]
fn a_default_store_reaches_two_hops() {
    assert_eq!(
        IndexStore::default().hops(),
        nexus_nook::store::DEFAULT_HOPS
    );
    assert_eq!(IndexStore::default().hops(), IndexStore::new(2).hops());
}

/// An author's scopes are found among other authors' sorted before and after them, on every homeserver and in the
/// group asked for only.
#[tokio::test]
async fn finds_an_authors_scopes_among_everyone_elses() {
    let (seed, hs1, hs2) = (key(), key(), key());
    let mut authors: Vec<String> = (0..5).map(|_| key()).collect();
    authors.sort();
    let middle = authors[2].clone();
    let mut runs: Vec<Run> = authors
        .iter()
        .flat_map(|author| {
            [
                graph(author, &hs1, 0, 5, vec![]),
                graph(author, &hs2, 0, 5, vec![]),
            ]
        })
        .collect();
    let mut activity = graph(&middle, &hs1, 0, 5, vec![]);
    activity.group = "activity".into();
    runs.push(activity);
    let files = MemoryFiles::default();
    put(&files, &hot(), &file(&seed, hot_part(0, &[]), "app", runs));
    let (index, _) = UserIndex::load(&files, &seed).await;

    let found: Vec<(&str, &str)> = index
        .scopes_of(&middle, "graph")
        .map(|key| (key.author.as_str(), key.homeserver.as_str()))
        .collect();
    let mut expected = vec![
        (middle.as_str(), hs1.as_str()),
        (middle.as_str(), hs2.as_str()),
    ];
    expected.sort();
    assert_eq!(found, expected);
    assert_eq!(index.scopes_of(&middle, "activity").count(), 1);
    assert_eq!(index.scopes_of(&seed, "graph").count(), 0);
}
