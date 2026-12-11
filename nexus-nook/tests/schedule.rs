//! N7: the scheduler writes a user's folder soon after a change near them, later after one further out, never for an
//! idle user, and holds their indexer lock. N8b: it drops a user whose homeserver refuses the grant. In memory, on
//! tokio's paused clock.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use nexus_nook::index::layout::{delta_path, folder_of, full_path, hot_path, SOCIAL_GROUPS};
use nexus_nook::index::merge::compact_runs;
use nexus_nook::index::{decode, Cursor, Entry, HomeserverRow, IndexFile, Part, Run};
use nexus_nook::schedule::{Changes, LockState, ScheduleOptions, Scheduler, Urgency, INDEXER_LOCK};
use nexus_nook::store::{
    FileLock, IndexFiles, IndexWrites, MemoryFiles, ScopeKey, WriteError, FOLLOWS_PREFIX,
};
use nexus_nook::writer::{IndexSource, Snapshot, TakenIn, Writer, WriterOptions};
use tokio::sync::watch;
use tokio::time::sleep;

const SEED: &str = "seed";
const HS: &str = "hs";

fn folder() -> String {
    full_path(&folder_of(&SOCIAL_GROUPS))
}

fn posts(author: &str, tail: u64, head: u64, cursors: &[u64]) -> Run {
    Run {
        author: author.into(),
        homeserver: HS.into(),
        group: "activity".into(),
        tail: Cursor(tail),
        head: Cursor(head),
        entries: cursors
            .iter()
            .map(|cursor| Entry::Record {
                path: format!("/pub/social/v1/posts/{author}{cursor:08}.json"),
                cursor: Cursor(*cursor),
                hash: None,
            })
            .collect(),
    }
}

fn follows(author: &str, head: u64, followees: &[&str]) -> Run {
    Run {
        author: author.into(),
        homeserver: HS.into(),
        group: "graph".into(),
        tail: Cursor(0),
        head: Cursor(head),
        entries: followees
            .iter()
            .enumerate()
            .map(|(i, followee)| Entry::Record {
                path: format!("{FOLLOWS_PREFIX}{followee}.json"),
                cursor: Cursor(i as u64 + 1),
                hash: None,
            })
            .collect(),
    }
}

/// A user's index in memory, with the changes the reader would note.
struct Source {
    snap: Mutex<Snapshot>,
    changes: Mutex<HashMap<String, Urgency>>,
    fails: AtomicBool,
    /// The source does not hold the user's index: every flush fails.
    unknown: AtomicBool,
    snapshots: AtomicUsize,
}

impl Source {
    fn new() -> Arc<Self> {
        let source = Arc::new(Self {
            snap: Mutex::new(Snapshot {
                seed: SEED.into(),
                hops: 2,
                window_days: 30.0,
                members: BTreeMap::from([(SEED.to_owned(), 0), ("ann".to_owned(), 1)]),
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
            changes: Mutex::new(HashMap::new()),
            fails: AtomicBool::new(false),
            unknown: AtomicBool::new(false),
            snapshots: AtomicUsize::new(0),
        });
        source.add(
            &[follows(SEED, 10, &["ann"]), follows("ann", 10, &[])],
            None,
        );
        source
    }

    /// Adds runs, as a read would, noting the change with `urgency`.
    fn add(&self, runs: &[Run], urgency: Option<Urgency>) {
        let mut snap = self.snap.lock().unwrap();
        for run in runs {
            let held = snap.scopes.entry(ScopeKey::of(run)).or_default();
            held.push(run.clone());
            *held = compact_runs(held).unwrap();
        }
        if let Some(urgency) = urgency {
            self.changes
                .lock()
                .unwrap()
                .insert(SEED.to_owned(), urgency);
        }
    }
}

#[async_trait]
impl IndexSource for Source {
    fn snapshot(&self, _seed: &str) -> Option<Snapshot> {
        self.snapshots.fetch_add(1, Ordering::SeqCst);
        if self.unknown.load(Ordering::SeqCst) {
            return None;
        }
        Some(self.snap.lock().unwrap().clone())
    }

    async fn take_in(&self, _seed: &str, files: &[IndexFile]) -> TakenIn {
        TakenIn {
            applied: vec![true; files.len()],
            pending: false,
        }
    }
}

impl Changes for Source {
    fn take_changes(&self) -> HashMap<String, Urgency> {
        std::mem::take(&mut *self.changes.lock().unwrap())
    }

    fn reading_fails(&self, _seed: &str) -> bool {
        self.fails.load(Ordering::SeqCst)
    }
}

struct World {
    files: Arc<MemoryFiles>,
    source: Arc<Source>,
    scheduler: Arc<Scheduler<Source>>,
    stop: watch::Sender<bool>,
    running: tokio::task::JoinHandle<()>,
}

/// A scheduler for the seed, running.
async fn world(files: Arc<MemoryFiles>) -> World {
    world_with(files, ScheduleOptions::default()).await
}

async fn world_with(files: Arc<MemoryFiles>, options: ScheduleOptions) -> World {
    let source = Source::new();
    let writer = Arc::new(Writer::new("nook", WriterOptions::default()));
    let scheduler = Arc::new(Scheduler::new(writer, source.clone(), options));
    scheduler.add_user(SEED, files.clone()).await.unwrap();
    let (stop, shutdown) = watch::channel(false);
    let running = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.run(shutdown).await }
    });
    World {
        files,
        source,
        scheduler,
        stop,
        running,
    }
}

impl World {
    fn writes(&self) -> u64 {
        self.scheduler.writes(SEED).unwrap()
    }

    async fn delta(&self) -> Option<IndexFile> {
        let bytes = self
            .files
            .read(&delta_path(&folder(), "nook"))
            .await
            .unwrap()?;
        Some(decode(&bytes).unwrap())
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_folder_is_folded_at_once_and_a_change_near_the_user_is_written_within_seconds() {
    let world = world(Arc::new(MemoryFiles::default())).await;
    sleep(Duration::from_secs(7)).await;
    assert_eq!(world.writes(), 1, "the first fold");
    assert!(world
        .files
        .read(&hot_path(&folder()))
        .await
        .unwrap()
        .is_some());

    world
        .source
        .add(&[posts("ann", 0, 20, &[15])], Some(Urgency::Soon));
    sleep(Duration::from_secs(3)).await;
    assert_eq!(
        world.writes(),
        1,
        "changes close together wait to share a write"
    );
    sleep(Duration::from_secs(4)).await;
    assert_eq!(world.writes(), 2);
    let delta = world.delta().await.expect("the change went into the delta");
    assert_eq!(delta.part, Part::Delta { gen: 1, base: 0 });
}

#[tokio::test(start_paused = true)]
async fn a_change_further_out_waits_minutes_and_an_idle_user_costs_no_writes() {
    let world = world(Arc::new(MemoryFiles::default())).await;
    sleep(Duration::from_secs(7)).await;
    assert_eq!(world.writes(), 1);

    world
        .source
        .add(&[posts("ann", 0, 20, &[15])], Some(Urgency::Later));
    sleep(Duration::from_secs(4 * 60)).await;
    assert_eq!(world.writes(), 1, "not before five minutes");
    sleep(Duration::from_secs(70)).await;
    assert_eq!(world.writes(), 2);

    // Three idle hours: the hourly checks find the delta not due to fold and write nothing.
    sleep(Duration::from_secs(3 * 60 * 60)).await;
    assert_eq!(world.writes(), 2);
}

#[tokio::test(start_paused = true)]
async fn holds_the_indexer_lock_waits_for_a_device_and_lets_it_go_while_reading_fails() {
    let files = Arc::new(MemoryFiles::default());
    // A device is the indexer when the Nook starts.
    let device = files
        .lock(INDEXER_LOCK, Duration::from_secs(300))
        .await
        .unwrap();
    let world = world(files.clone()).await;
    sleep(Duration::from_secs(7)).await;
    assert_eq!(world.scheduler.lock_state(SEED), Some(LockState::NotHeld));
    assert_eq!(world.writes(), 1, "the Nook writes without the lock");

    files.unlock(&device).await.unwrap();
    sleep(Duration::from_secs(16)).await;
    assert_eq!(world.scheduler.lock_state(SEED), Some(LockState::Held));
    assert!(files
        .lock(INDEXER_LOCK, Duration::from_secs(30))
        .await
        .is_err());

    // Reading the user's homeserver fails: the lock goes, so a device can index.
    world.source.fails.store(true, Ordering::SeqCst);
    sleep(Duration::from_secs(16)).await;
    assert_eq!(world.scheduler.lock_state(SEED), Some(LockState::NotHeld));
    let device = files
        .lock(INDEXER_LOCK, Duration::from_secs(30))
        .await
        .unwrap();
    files.unlock(&device).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_change_waiting_at_shutdown_is_written_and_the_lock_released() {
    let files = Arc::new(MemoryFiles::default());
    let world = world(files.clone()).await;
    sleep(Duration::from_secs(7)).await;
    assert_eq!(world.scheduler.lock_state(SEED), Some(LockState::Held));

    world
        .source
        .add(&[posts("ann", 0, 20, &[15])], Some(Urgency::Later));
    sleep(Duration::from_secs(2)).await;
    let World {
        stop,
        running,
        scheduler: _scheduler,
        files: _,
        source: _,
    } = world;
    stop.send(true).unwrap();
    running.await.unwrap();
    let delta = files.read(&delta_path(&folder(), "nook")).await.unwrap();
    assert!(delta.is_some(), "the waiting change was written");
    let lock = files.lock(INDEXER_LOCK, Duration::from_secs(30)).await;
    assert!(lock.is_ok(), "the indexer lock was released");
}

#[tokio::test(start_paused = true)]
async fn the_lock_is_kept_while_every_flush_slot_is_busy() {
    // No flush slot at all: lock calls don't wait on folds.
    let options = ScheduleOptions {
        concurrency: 0,
        ..ScheduleOptions::default()
    };
    let files = Arc::new(MemoryFiles::default());
    let world = world_with(files.clone(), options).await;
    sleep(Duration::from_secs(2)).await;
    assert_eq!(world.scheduler.lock_state(SEED), Some(LockState::Held));
    // Well past the 30 s lifetime: the refreshes kept it.
    sleep(Duration::from_secs(120)).await;
    assert_eq!(world.scheduler.lock_state(SEED), Some(LockState::Held));
    assert!(files
        .lock(INDEXER_LOCK, Duration::from_secs(30))
        .await
        .is_err());
    assert_eq!(world.writes(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_failed_write_waits_its_delay_before_trying_again() {
    let world = world(Arc::new(MemoryFiles::default())).await;
    world.source.unknown.store(true, Ordering::SeqCst);
    // The first fold fails every time; each try waits the 5 s of a change near the user.
    sleep(Duration::from_secs(31)).await;
    let tries = world.source.snapshots.load(Ordering::SeqCst);
    assert!((5..=7).contains(&tries), "{tries} tries in 31 s");
    assert_eq!(world.writes(), 0);

    world.source.unknown.store(false, Ordering::SeqCst);
    sleep(Duration::from_secs(6)).await;
    assert_eq!(world.writes(), 1, "written once the source holds the index");
}

#[tokio::test(start_paused = true)]
async fn a_user_whose_grant_is_refused_is_dropped_and_reported() {
    let world = world(Arc::new(MemoryFiles::default())).await;
    sleep(Duration::from_secs(7)).await;
    assert_eq!(world.scheduler.lock_state(SEED), Some(LockState::Held));
    assert!(world.scheduler.take_revoked().is_empty());

    // The grant is revoked: the next lock refresh is refused, and the user is dropped within one refresh.
    world.files.deny();
    let reported =
        tokio::time::timeout(Duration::from_secs(20), world.scheduler.revoked_notified()).await;
    assert!(reported.is_ok(), "reported within one lock refresh");
    assert_eq!(world.scheduler.take_revoked(), vec![SEED.to_owned()]);
    assert_eq!(world.scheduler.lock_state(SEED), None);
    assert_eq!(world.scheduler.writes(SEED), None);

    // A change noted for them afterwards writes nothing.
    world
        .source
        .add(&[posts("ann", 0, 20, &[15])], Some(Urgency::Soon));
    sleep(Duration::from_secs(10)).await;
    assert!(world.scheduler.take_revoked().is_empty());
    let _ = world.stop.send(true);
    world.running.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_refused_write_drops_the_user_too() {
    let world = world(Arc::new(MemoryFiles::default())).await;
    sleep(Duration::from_secs(7)).await;
    world.files.deny();
    world
        .source
        .add(&[posts("ann", 0, 20, &[15])], Some(Urgency::Soon));
    // The write comes 5 s after the change (the default soon delay), before the lock's next refresh at 15 s.
    sleep(Duration::from_secs(6)).await;
    assert_eq!(world.scheduler.take_revoked(), vec![SEED.to_owned()]);
    let _ = world.stop.send(true);
    world.running.await.unwrap();
}

/// Files whose lock calls and writes take `delay`, as a slow homeserver's; the indexer lock takes three times as long.
struct Slow {
    inner: Arc<MemoryFiles>,
    delay: Duration,
    /// While set, writing `hot` fails, as a homeserver error would: the fold stops and the flush writes the delta.
    refuse_hot: AtomicBool,
}

#[async_trait]
impl IndexFiles for Slow {
    async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.inner.read(path).await
    }

    async fn list(&self, dir: &str) -> anyhow::Result<Vec<String>> {
        self.inner.list(dir).await
    }
}

#[async_trait]
impl IndexWrites for Slow {
    async fn list_all(&self, dir: &str) -> anyhow::Result<Vec<String>> {
        self.inner.list_all(dir).await
    }

    async fn write(&self, path: &str, bytes: Vec<u8>) -> Result<(), WriteError> {
        sleep(self.delay).await;
        self.inner.write(path, bytes).await
    }

    async fn delete(&self, path: &str) -> Result<(), WriteError> {
        self.inner.delete(path).await
    }

    async fn lock(&self, path: &str, timeout: Duration) -> Result<FileLock, WriteError> {
        let delay = if path == INDEXER_LOCK {
            self.delay * 3
        } else {
            self.delay
        };
        sleep(delay).await;
        self.inner.lock(path, timeout).await
    }

    async fn refresh_lock(&self, lock: &mut FileLock, timeout: Duration) -> Result<(), WriteError> {
        self.inner.refresh_lock(lock, timeout).await
    }

    async fn write_locked(&self, lock: &FileLock, bytes: Vec<u8>) -> Result<(), WriteError> {
        sleep(self.delay).await;
        if self.refuse_hot.load(Ordering::SeqCst) {
            return Err(WriteError::Other(anyhow::anyhow!("writing hot failed")));
        }
        self.inner.write_locked(lock, bytes).await
    }

    async fn delete_locked(&self, lock: &FileLock) -> Result<(), WriteError> {
        self.inner.delete_locked(lock).await
    }

    async fn unlock(&self, lock: &FileLock) -> Result<(), WriteError> {
        self.inner.unlock(lock).await
    }
}

/// A user enrolled again while their old slot's calls still run: the new slot waits for the old flush to end before
/// reading the folder, and the old calls' refusals don't drop the new slot.
#[tokio::test(start_paused = true)]
async fn a_user_added_again_is_not_touched_by_the_old_slots_calls() {
    let old = Arc::new(MemoryFiles::default());
    let source = Source::new();
    let writer = Arc::new(Writer::new("nook", WriterOptions::default()));
    let scheduler = Arc::new(Scheduler::new(
        writer,
        source.clone(),
        ScheduleOptions::default(),
    ));
    scheduler
        .add_user(
            SEED,
            Arc::new(Slow {
                inner: old.clone(),
                delay: Duration::from_secs(10),
                refuse_hot: AtomicBool::new(false),
            }),
        )
        .await
        .unwrap();
    let (stop, shutdown) = watch::channel(false);
    let running = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.run(shutdown).await }
    });

    // The old grant is revoked. Its first fold (from 5 s, 10 s to lock `hot`) is refused at 15 s, and its indexer lock
    // call at 30 s, after the new slot is in.
    sleep(Duration::from_secs(1)).await;
    old.deny();
    sleep(Duration::from_secs(6)).await;
    let added = tokio::time::Instant::now();
    let new = Arc::new(MemoryFiles::default());
    scheduler.add_user(SEED, new.clone()).await.unwrap();
    assert!(
        added.elapsed() >= Duration::from_secs(7),
        "waited for the old flush, refused 15 s in"
    );

    sleep(Duration::from_secs(25)).await;
    assert!(
        scheduler.take_revoked().is_empty(),
        "the old slot's refusals are dropped"
    );
    assert_eq!(scheduler.lock_state(SEED), Some(LockState::Held));
    assert!(new.read(&hot_path(&folder())).await.unwrap().is_some());
    let _ = stop.send(true);
    running.await.unwrap();
}

/// A scheduler for the seed over `files`, reading `source`, running.
async fn start<F: IndexWrites + 'static>(
    source: Arc<Source>,
    files: Arc<F>,
) -> (Arc<Scheduler<Source>>, watch::Sender<bool>) {
    let writer = Arc::new(Writer::new("nook", WriterOptions::default()));
    let scheduler = Arc::new(Scheduler::new(writer, source, ScheduleOptions::default()));
    scheduler.add_user(SEED, files).await.unwrap();
    let (stop, shutdown) = watch::channel(false);
    tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.run(shutdown).await }
    });
    (scheduler, stop)
}

/// A fold that waits for the reader to read the whole circle is tried again at the soon tier, and folds once it can.
#[tokio::test(start_paused = true)]
async fn a_fold_waiting_for_the_reader_is_tried_again_soon() {
    let files = Arc::new(MemoryFiles::default());
    let source = Source::new();
    source.snap.lock().unwrap().whole = false;
    let (_scheduler, _stop) = start(source.clone(), files.clone()).await;

    sleep(Duration::from_secs(31)).await;
    let tries = source.snapshots.load(Ordering::SeqCst);
    assert!((5..=7).contains(&tries), "{tries} tries in 31 s");
    assert!(files.read(&hot_path(&folder())).await.unwrap().is_none());

    source.snap.lock().unwrap().whole = true;
    sleep(Duration::from_secs(6)).await;
    assert!(
        files.read(&hot_path(&folder())).await.unwrap().is_some(),
        "folded once the circle is read"
    );
}

/// A fold that fails ends as a delta, which reports success: it is tried again at the later tier, not every 5 s.
#[tokio::test(start_paused = true)]
async fn a_failed_fold_waits_the_later_tier() {
    let inner = Arc::new(MemoryFiles::default());
    let files = Arc::new(Slow {
        inner: inner.clone(),
        delay: Duration::ZERO,
        refuse_hot: AtomicBool::new(true),
    });
    let source = Source::new();
    let (scheduler, _stop) = start(source.clone(), files.clone()).await;

    // The first flush, at 5 s, folds and fails, then writes the delta.
    sleep(Duration::from_secs(6)).await;
    assert_eq!(scheduler.writes(SEED).unwrap(), 1, "the delta");
    let tried = source.snapshots.load(Ordering::SeqCst);
    sleep(Duration::from_secs(4 * 60)).await;
    assert_eq!(
        source.snapshots.load(Ordering::SeqCst),
        tried,
        "no try before the later tier"
    );
    assert!(inner.read(&hot_path(&folder())).await.unwrap().is_none());

    files.refuse_hot.store(false, Ordering::SeqCst);
    sleep(Duration::from_secs(60)).await;
    assert!(
        inner.read(&hot_path(&folder())).await.unwrap().is_some(),
        "folded at the later tier"
    );
}
