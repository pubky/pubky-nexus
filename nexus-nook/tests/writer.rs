//! N6: the writer saves a user's index as pubky-app's folder, in memory: deltas, folds, packs, and the files it must
//! never write over.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use nexus_nook::index::layout::{delta_path, folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::index::merge::compact_runs;
use nexus_nook::index::{decode, encode, Cursor, Entry, HomeserverRow, IndexFile, Part, Run};
use nexus_nook::store::{
    IndexFiles, IndexWrites, MemoryFiles, ScopeKey, UserIndex, FOLLOWS_PREFIX,
};
use nexus_nook::writer::{
    Flushed, IndexSource, SavedState, Snapshot, TakenIn, Writer, WriterError, WriterOptions,
};

const SEED: &str = "seed";
const HS: &str = "hs";

fn folder() -> String {
    full_path(&folder_of(&SOCIAL_GROUPS))
}

fn hot() -> String {
    hot_path(&folder())
}

fn record(path: &str, cursor: u64) -> Entry {
    Entry::Record {
        path: path.into(),
        cursor: Cursor(cursor),
        hash: Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
    }
}

fn run(author: &str, group: &str, tail: u64, head: u64, entries: Vec<Entry>) -> Run {
    Run {
        author: author.into(),
        homeserver: HS.into(),
        group: group.into(),
        tail: Cursor(tail),
        head: Cursor(head),
        entries,
    }
}

fn follows(author: &str, tail: u64, head: u64, followees: &[(&str, u64)]) -> Run {
    let entries = followees
        .iter()
        .map(|(followee, cursor)| record(&format!("{FOLLOWS_PREFIX}{followee}.json"), *cursor))
        .collect();
    run(author, "graph", tail, head, entries)
}

fn posts(author: &str, tail: u64, head: u64, cursors: &[u64]) -> Run {
    let entries = cursors
        .iter()
        .map(|cursor| {
            record(
                &format!("/pub/social/v1/posts/{author}{cursor:08}/x.json"),
                *cursor,
            )
        })
        .collect();
    run(author, "activity", tail, head, entries)
}

/// A user's index in memory, as the reader would hold it.
struct Source {
    snap: Mutex<Snapshot>,
    /// Files taken in name someone the reader has not read yet, as another writer's new follow would.
    unread_in_files: Mutex<bool>,
}

impl Source {
    fn new(members: &[(&str, u64)], runs: Vec<Run>) -> Self {
        let source = Self {
            unread_in_files: Mutex::new(false),
            snap: Mutex::new(Snapshot {
                seed: SEED.into(),
                hops: 2,
                window_days: 30.0,
                members: members
                    .iter()
                    .map(|(user, hop)| ((*user).into(), *hop))
                    .collect(),
                homeservers: BTreeMap::from([(
                    HS.to_owned(),
                    HomeserverRow {
                        homeserver: HS.into(),
                        epoch: "c1.nook".into(),
                        mark: None,
                    },
                )]),
                whole: true,
                ..Snapshot::default()
            }),
        };
        source.add(&runs);
        source
    }

    fn add(&self, runs: &[Run]) {
        let mut snap = self.snap.lock().unwrap();
        for run in runs {
            let key = ScopeKey::of(run);
            let held = snap.scopes.entry(key).or_default();
            held.push(run.clone());
            *held = compact_runs(held).unwrap();
        }
    }

    fn set_whole(&self, whole: bool) {
        self.snap.lock().unwrap().whole = whole;
    }

    fn add_member(&self, user: &str, hop: u64) {
        self.snap.lock().unwrap().members.insert(user.into(), hop);
    }

    fn scopes(&self) -> BTreeMap<ScopeKey, Vec<Run>> {
        self.snap.lock().unwrap().scopes.clone()
    }
}

#[async_trait]
impl IndexSource for Source {
    fn snapshot(&self, _seed: &str) -> Option<Snapshot> {
        Some(self.snap.lock().unwrap().clone())
    }

    async fn take_in(&self, _seed: &str, files: &[IndexFile]) -> TakenIn {
        // As the reader's: a leaf it dropped stays out.
        let dropped = self.snap.lock().unwrap().dropped.clone();
        for file in files {
            let runs: Vec<Run> = file
                .runs
                .iter()
                .filter(|run| !dropped.contains(&ScopeKey::of(run)))
                .cloned()
                .collect();
            self.add(&runs);
        }
        if !files.is_empty() && *self.unread_in_files.lock().unwrap() {
            self.set_whole(false);
        }
        TakenIn {
            applied: vec![true; files.len()],
            pending: false,
        }
    }

    fn dropped_written(&self, _seed: &str, dropped: &std::collections::BTreeSet<ScopeKey>) {
        self.snap
            .lock()
            .unwrap()
            .dropped
            .retain(|key| !dropped.contains(key));
    }
}

impl Source {
    /// Drops `author`'s leaves, as the reader prunes them: gone from the index, noted for the writer.
    fn drop_leaves_of(&self, author: &str) {
        let mut snap = self.snap.lock().unwrap();
        let keys: Vec<ScopeKey> = snap
            .scopes
            .keys()
            .filter(|key| key.author == author)
            .cloned()
            .collect();
        for key in keys {
            snap.scopes.remove(&key);
            snap.dropped.insert(key);
        }
    }
}

fn writer(id: &str) -> Writer {
    Writer::new(
        id,
        WriterOptions {
            lock_refresh: Duration::from_millis(50),
            ..WriterOptions::default()
        },
    )
}

async fn bytes(files: &MemoryFiles, path: &str) -> Option<Vec<u8>> {
    IndexFiles::read(files, path).await.unwrap()
}

async fn read(files: &MemoryFiles, path: &str) -> IndexFile {
    decode(&bytes(files, path).await.expect("the file is there")).expect("the file decodes")
}

/// What the folder holds, loaded as any device loads it: per scope, the compacted runs.
async fn loaded(files: &MemoryFiles) -> BTreeMap<ScopeKey, Vec<Run>> {
    let (index, report) = UserIndex::load(files, SEED).await;
    assert!(report.refused.is_empty(), "{report:?}");
    index.scopes
}

fn same(a: &BTreeMap<ScopeKey, Vec<Run>>, b: &BTreeMap<ScopeKey, Vec<Run>>) {
    let entries =
        |scopes: &BTreeMap<ScopeKey, Vec<Run>>| -> BTreeMap<ScopeKey, Vec<(String, u64)>> {
            scopes
                .iter()
                .map(|(key, runs)| {
                    let mut all: Vec<(String, u64)> = runs
                        .iter()
                        .flat_map(|run| &run.entries)
                        .map(|entry| (entry.path().to_owned(), entry.cursor().0))
                        .collect();
                    all.sort();
                    (key.clone(), all)
                })
                .collect()
        };
    assert_eq!(entries(a), entries(b));
}

#[tokio::test]
async fn the_first_flush_folds_then_changes_go_into_the_delta() {
    let files = MemoryFiles::default();
    let source = Source::new(
        &[(SEED, 0), ("ann", 1)],
        vec![
            follows(SEED, 0, 10, &[("ann", 5)]),
            posts(SEED, 0, 10, &[7]),
            follows("ann", 0, 12, &[]),
            posts("ann", 0, 12, &[11]),
        ],
    );
    let nook = writer("nook");
    let mut state = nook.recover(&files, SEED).await.unwrap();
    assert!(!state.hot_known);

    // No `hot` yet: the first flush folds, and `hot` holds the whole index.
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    let hot_file = read(&files, &hot()).await;
    assert!(matches!(hot_file.part, Part::Hot { shards: 0, .. }));
    same(&loaded(&files).await, &source.scopes());

    // Nothing changed: nothing written.
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 2_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Unchanged);

    // A new post goes into the delta, alone.
    source.add(&[posts("ann", 12, 20, &[18])]);
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 3_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    let delta = read(&files, &delta_path(&folder(), "nook")).await;
    assert_eq!(delta.part, Part::Delta { gen: 1, base: 0 });
    assert_eq!(delta.runs.len(), 1, "{:?}", delta.runs);
    assert_eq!(delta.runs[0].tail, Cursor(12));
    same(&loaded(&files).await, &source.scopes());

    // A day later the delta is folded: `hot` records generation 1 folded.
    let day = 24 * 60 * 60 * 1000;
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 3_000 + day)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    let Part::Hot { folded, .. } = read(&files, &hot()).await.part else {
        panic!("hot");
    };
    assert_eq!(folded.len(), 1);
    assert_eq!((folded[0].writer.as_str(), folded[0].gen), ("nook", 1));
    same(&loaded(&files).await, &source.scopes());

    // Restarted, the Nook carries on from generation 1.
    let recovered = nook.recover(&files, SEED).await.unwrap();
    assert!(recovered.hot_known);
    assert_eq!((recovered.gen, recovered.base_gen), (1, 1));
}

#[tokio::test]
async fn hot_names_the_circle_only_once_it_is_read_and_again_when_it_moves() {
    let files = MemoryFiles::default();
    let source = Source::new(
        &[(SEED, 0), ("ann", 1)],
        vec![
            follows(SEED, 0, 10, &[("ann", 5)]),
            posts(SEED, 0, 10, &[7]),
        ],
    );
    source.set_whole(false);
    let nook = writer("nook");
    let mut state = nook.recover(&files, SEED).await.unwrap();

    // Ann is not read yet: no `hot` naming the seed alone, whose members pubky-app would take over the delta's.
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    assert!(bytes(&files, &hot()).await.is_none());

    // Ann read: the next flush folds the whole circle.
    source.add(&[follows("ann", 0, 12, &[]), posts("ann", 0, 12, &[11])]);
    source.set_whole(true);
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 2_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    let named: Vec<String> = read(&files, &hot())
        .await
        .members
        .into_iter()
        .map(|member| member.user)
        .collect();
    assert_eq!(named, vec!["ann".to_owned(), SEED.to_owned()]);
    assert_eq!(state.hot_members, Some(named.into_iter().collect()));

    // A new post alone goes into the delta; a new member folds at once, so `hot` names them.
    source.add(&[posts("ann", 12, 20, &[18])]);
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 3_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    source.add_member("bea", 2);
    source.add(&[
        follows("ann", 20, 30, &[("bea", 25)]),
        posts("bea", 0, 9, &[4]),
    ]);
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 4_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    assert!(read(&files, &hot())
        .await
        .members
        .iter()
        .any(|member| member.user == "bea"));
    same(&loaded(&files).await, &source.scopes());

    // Restarted, the Nook knows the members `hot` names: an unchanged circle folds nothing.
    let mut recovered = nook.recover(&files, SEED).await.unwrap();
    let flushed = nook
        .flush(&files, &source, SEED, &mut recovered, true, 5_000)
        .await
        .unwrap();
    assert_ne!(flushed, Flushed::Folded);
}

#[tokio::test]
async fn a_fold_stops_before_writing_when_the_shared_files_name_someone_not_read() {
    let files = MemoryFiles::default();
    let runs = vec![
        follows(SEED, 0, 10, &[("ann", 5)]),
        posts(SEED, 0, 10, &[7]),
        follows("ann", 0, 12, &[]),
        posts("ann", 0, 12, &[11]),
    ];
    let source = Source::new(&[(SEED, 0), ("ann", 1)], runs.clone());
    let nook = writer("nook");
    let mut state = nook.recover(&files, SEED).await.unwrap();
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    // Another device saves a delta: a fold takes it in.
    let other = Source::new(&[(SEED, 0), ("ann", 1)], runs);
    other.add(&[posts(SEED, 10, 20, &[15])]);
    let device = writer("wb");
    let mut device_state = device.recover(&files, SEED).await.unwrap();
    assert_eq!(
        device
            .flush(&files, &other, SEED, &mut device_state, false, 2_000)
            .await
            .unwrap(),
        Flushed::Delta
    );
    // The Nook's own change waits in its delta for the fold a day later.
    source.add(&[posts("ann", 12, 20, &[18])]);
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 3_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    let before = bytes(&files, &hot()).await;

    // The other device's delta names someone the reader has not read: the fold stops before writing anything.
    *source.unread_in_files.lock().unwrap() = true;
    let day = 24 * 60 * 60 * 1000;
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 3_000 + day)
        .await
        .unwrap();
    // Its delta already holds every change: nothing written.
    assert_eq!(flushed, Flushed::Unchanged);
    assert!(state.fold_waits);
    assert_eq!(bytes(&files, &hot()).await, before);

    // Read whole again: the next flush folds.
    source.set_whole(true);
    *source.unread_in_files.lock().unwrap() = false;
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 4_000 + day)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    assert!(!state.fold_waits);
}

#[tokio::test]
async fn a_fold_takes_in_another_writers_delta_and_loses_nothing() {
    let files = MemoryFiles::default();
    let source = Source::new(
        &[(SEED, 0), ("ann", 1)],
        vec![
            follows(SEED, 0, 10, &[("ann", 5)]),
            follows("ann", 0, 10, &[]),
        ],
    );
    let nook = writer("nook");
    let mut state = nook.recover(&files, SEED).await.unwrap();
    nook.flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();

    // A phone writes its delta with Ann's post the Nook has not read.
    let mut phone = read(&files, &hot()).await;
    phone.part = Part::Delta { gen: 3, base: 0 };
    phone.writer = "phone".into();
    phone.written_at = 1_500;
    phone.runs = vec![posts("ann", 0, 9, &[8])];
    let phone_path = delta_path(&folder(), "phone");
    files.put(&phone_path, encode(&phone).unwrap());

    // The Nook's change goes into its delta, which is folded a day later.
    source.add(&[posts(SEED, 10, 20, &[15])]);
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 2_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    let day = 24 * 60 * 60 * 1000;
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 2_000 + day)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);

    let Part::Hot { folded, .. } = read(&files, &hot()).await.part else {
        panic!("hot");
    };
    assert!(
        folded
            .iter()
            .any(|folded| folded.writer == "phone" && folded.gen == 3),
        "{folded:?}"
    );
    let scopes = loaded(&files).await;
    let ann_posts = ScopeKey {
        author: "ann".into(),
        homeserver: HS.into(),
        group: "activity".into(),
    };
    assert!(
        scopes.contains_key(&ann_posts),
        "the phone's post is in the folder"
    );
    same(&scopes, &source.scopes());
    // Not expired yet: the phone's delta stays beside `hot`.
    assert!(files.paths().contains(&phone_path));
}

#[tokio::test]
async fn an_unreadable_hot_is_never_written_over() {
    let files = MemoryFiles::default();
    files.put(&hot(), b"not an index file".to_vec());
    let source = Source::new(&[(SEED, 0)], vec![follows(SEED, 0, 10, &[])]);
    let nook = writer("nook");
    let mut state = nook.recover(&files, SEED).await.unwrap();
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    let held = bytes(&files, &hot()).await.unwrap();
    assert_eq!(held, b"not an index file");
    let delta = read(&files, &delta_path(&folder(), "nook")).await;
    same(
        &BTreeMap::from([(ScopeKey::of(&delta.runs[0]), delta.runs.clone())]),
        &source.scopes(),
    );
}

#[tokio::test]
async fn while_another_writer_folds_the_delta_is_written() {
    let files = MemoryFiles::default();
    let held = files.lock(&hot(), Duration::from_secs(30)).await.unwrap();
    let source = Source::new(&[(SEED, 0)], vec![follows(SEED, 0, 10, &[])]);
    let nook = writer("nook");
    let mut state = SavedState::default();
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    assert!(!files.paths().contains(&hot()));
    files.unlock(&held).await.unwrap();
}

#[tokio::test]
async fn past_the_hot_bound_authors_spread_over_packs() {
    let files = MemoryFiles::default();
    let people: Vec<String> = (0..40).map(|i| format!("p{i:02}")).collect();
    let mut members = vec![(SEED, 0)];
    members.extend(people.iter().map(|user| (user.as_str(), 1)));
    let mut runs = vec![follows(
        SEED,
        0,
        100,
        &people
            .iter()
            .enumerate()
            .map(|(i, user)| (user.as_str(), i as u64 + 1))
            .collect::<Vec<_>>(),
    )];
    for (i, user) in people.iter().enumerate() {
        let base = 1000 * (i as u64 + 1);
        runs.push(follows(user, 0, base, &[]));
        runs.push(posts(
            user,
            base,
            base + 500,
            &(base + 1..base + 400).collect::<Vec<_>>(),
        ));
    }
    let source = Source::new(&members, runs);
    let nook = Writer::new(
        "nook",
        WriterOptions {
            hot_max_bytes: 16 * 1024,
            pack_split_bytes: 16 * 1024,
            ..WriterOptions::default()
        },
    );
    let mut state = nook.recover(&files, SEED).await.unwrap();
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    let Part::Hot { shards, packs, .. } = read(&files, &hot()).await.part else {
        panic!("hot");
    };
    assert!(shards >= 4, "{shards}");
    assert_eq!(packs.len() as u64, shards);
    same(&loaded(&files).await, &source.scopes());
}

/// An outsider's post and profile, as the reader saves them for a post of the circle pointing at it (N7c).
fn leaf(outsider: &str, post_id: &str, cursor: u64) -> Vec<Run> {
    vec![
        run(
            outsider,
            &format!("post:{post_id}"),
            0,
            cursor + 1,
            vec![record(
                &format!("/pub/social/v1/posts/{post_id}/{post_id}.json"),
                cursor,
            )],
        ),
        run(
            outsider,
            "profile",
            0,
            cursor + 1,
            vec![record("/pub/social/v1/profile.json", cursor - 1)],
        ),
    ]
}

/// N7c: leaves go into the same files as the circle, in `hot` and in deltas, and load back; their authors are never
/// written as members.
#[tokio::test]
async fn leaves_are_written_beside_the_circle_and_their_authors_are_no_members() {
    let files = MemoryFiles::default();
    let mut runs = vec![
        follows(SEED, 0, 10, &[("bob", 1)]),
        follows("bob", 0, 10, &[]),
    ];
    runs.extend(leaf("olga", "0034A0Z3XKS1G", 5));
    let source = Source::new(&[(SEED, 0), ("bob", 1)], runs);
    let nook = writer("nook");
    let mut state = nook.recover(&files, SEED).await.unwrap();
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    let hot = read(&files, &hot()).await;
    assert!(hot.runs.iter().any(|run| run.group == "post:0034A0Z3XKS1G"));
    assert!(hot.members.iter().all(|member| member.user != "olga"));
    same(&loaded(&files).await, &source.scopes());

    // A later leaf goes into the delta, its author no member there either.
    source.add(&leaf("pete", "0034A0Z3XKT00", 7));
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, false, 2_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    let delta = read(&files, &delta_path(&folder(), "nook")).await;
    assert_eq!(delta.runs.len(), 2);
    assert!(delta.members.is_empty(), "{:?}", delta.members);
    same(&loaded(&files).await, &source.scopes());
}

/// N7c: once `hot` holds part of the index, leaves go to the pack of their author's key, never `hot`.
#[tokio::test]
async fn past_the_hot_bound_leaves_go_to_their_authors_packs() {
    let files = MemoryFiles::default();
    let people: Vec<String> = (0..40).map(|i| format!("p{i:02}")).collect();
    let mut members = vec![(SEED, 0)];
    members.extend(people.iter().map(|user| (user.as_str(), 1)));
    let followed: Vec<(&str, u64)> = people
        .iter()
        .enumerate()
        .map(|(i, user)| (user.as_str(), i as u64 + 1))
        .collect();
    let mut runs = vec![follows(SEED, 0, 100, &followed)];
    for (i, user) in people.iter().enumerate() {
        let base = 1000 * (i as u64 + 1);
        runs.push(follows(user, 0, base, &[]));
        runs.push(posts(
            user,
            base,
            base + 500,
            &(base + 1..base + 400).collect::<Vec<_>>(),
        ));
    }
    for i in 0..8 {
        runs.extend(leaf(&format!("outsider{i}"), "0034A0Z3XKS1G", 5));
    }
    let source = Source::new(&members, runs);
    let nook = Writer::new(
        "nook",
        WriterOptions {
            hot_max_bytes: 16 * 1024,
            pack_split_bytes: 16 * 1024,
            ..WriterOptions::default()
        },
    );
    let mut state = nook.recover(&files, SEED).await.unwrap();
    nook.flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();
    let hot = read(&files, &hot()).await;
    let Part::Hot { shards, .. } = hot.part else {
        panic!("hot");
    };
    assert!(shards >= 4, "{shards}");
    assert!(hot.runs.iter().all(|run| !run.group.starts_with("post:")));
    assert!(hot
        .members
        .iter()
        .all(|member| !member.user.starts_with("outsider")));
    same(&loaded(&files).await, &source.scopes());

    // A leaf dropped later is folded out of its pack at the next flush, though nothing else is due and no author of
    // that pack changed.
    source.drop_leaves_of("outsider3");
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 2_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    let held = loaded(&files).await;
    assert!(held.keys().all(|key| key.author != "outsider3"));
    same(&held, &source.scopes());
    assert!(
        source.snap.lock().unwrap().dropped.is_empty(),
        "told it is written"
    );
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 3_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Unchanged, "nothing left to fold");
}

/// N7c: a flush that only has dropped leaves to clean, while another writer folds, fails so it is tried again: a
/// quiet user has no other flush that would. Once the lock is free it folds them out.
#[tokio::test]
async fn a_cleanup_fold_another_writer_holds_up_is_tried_again() {
    let files = MemoryFiles::default();
    let mut runs = vec![follows(SEED, 0, 10, &[])];
    runs.extend(leaf("olga", "0034A0Z3XKS1G", 5));
    let source = Source::new(&[(SEED, 0)], runs);
    let nook = writer("nook");
    let mut state = nook.recover(&files, SEED).await.unwrap();
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    assert_eq!(
        state.since, None,
        "no delta waits: an idle user is never checked"
    );

    // A later leaf goes into the Nook's delta, which the cleanup fold must not leave behind.
    source.add(&leaf("pete", "0034A0Z3XKT00", 7));
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, false, 1_500)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    let own = delta_path(&folder(), "nook");
    assert!(read(&files, &own)
        .await
        .runs
        .iter()
        .any(|run| run.author == "pete"));

    source.drop_leaves_of("olga");
    source.drop_leaves_of("pete");
    let held = files.lock(&hot(), Duration::from_secs(30)).await.unwrap();
    let error = nook
        .flush(&files, &source, SEED, &mut state, true, 2_000)
        .await
        .unwrap_err();
    assert!(matches!(error, WriterError::LeavesLeft(4)), "{error}");
    assert!(loaded(&files).await.keys().any(|key| key.author == "olga"));

    files.unlock(&held).await.unwrap();
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 3_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    let held = loaded(&files).await;
    assert!(held
        .keys()
        .all(|key| key.author != "olga" && key.author != "pete"));
    assert!(
        bytes(&files, &own).await.is_none(),
        "the folded delta is gone"
    );

    // The next change goes into a new delta, numbered past the folded one.
    source.add(&[follows(SEED, 10, 20, &[("bob", 15)])]);
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, false, 4_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    let Part::Delta { gen, base } = read(&files, &own).await.part else {
        panic!("delta");
    };
    assert!(gen > base, "{gen} > {base}");
    same(&loaded(&files).await, &source.scopes());
}

/// A flush that ended records the source's change count it wrote up to, whether it folded, wrote the delta or found
/// nothing to write; one that failed leaves it where it was.
#[tokio::test]
async fn a_flush_records_the_change_count_it_wrote() {
    let files = MemoryFiles::default();
    let source = Source::new(
        &[(SEED, 0), ("ann", 1)],
        vec![
            follows(SEED, 0, 10, &[("ann", 5)]),
            posts(SEED, 0, 10, &[7]),
        ],
    );
    let nook = writer("nook");
    let mut state = nook.recover(&files, SEED).await.unwrap();
    assert_eq!(state.written_seq, 0);

    source.snap.lock().unwrap().seq = 3;
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 1_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Folded);
    assert_eq!(state.written_seq, 3);

    source.add(&[posts(SEED, 10, 20, &[15])]);
    source.snap.lock().unwrap().seq = 4;
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, true, 2_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Delta);
    assert_eq!(state.written_seq, 4);

    source.snap.lock().unwrap().seq = 5;
    let flushed = nook
        .flush(&files, &source, SEED, &mut state, false, 3_000)
        .await
        .unwrap();
    assert_eq!(flushed, Flushed::Unchanged);
    assert_eq!(state.written_seq, 5);

    // The homeserver refuses the delta: the count stays.
    source.add(&[posts(SEED, 20, 30, &[25])]);
    source.snap.lock().unwrap().seq = 6;
    files.deny();
    assert!(nook
        .flush(&files, &source, SEED, &mut state, false, 4_000)
        .await
        .is_err());
    assert_eq!(state.written_seq, 5);
}
