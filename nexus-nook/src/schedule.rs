//! The scheduler: when each user's folder is written, and the lock that says the Nook is their indexer.
//!
//! The reader notes, per user, that their index gained entries and how soon their folder should have them
//! ([`Urgency`]). The scheduler flushes a user's folder a few seconds after a change by them or someone they follow,
//! a few minutes after one further out, and otherwise only checks hourly whether their delta is due to fold, which
//! writes nothing until it is. A few flushes run at once, one per user at a time.
//!
//! It also holds each user's indexer lock, a WebDAV lock on [`INDEXER_LOCK`] refreshed while it lives: its holder is
//! the user's indexer, and a device that sees it reads the folder instead of crawling. The Nook lets it go while
//! reading the user's homeserver fails, so a device takes over. The lock is not needed to write: the Nook's delta is
//! its own and the fold takes `hot`'s lock.
//!
//! A user whose homeserver refuses the Nook's grant (401 or 403, as after a revocation) is dropped at once and reported
//! ([`Scheduler::take_revoked`]), for the enrollment to forget them.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{watch, Notify};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::reader::NookReader;
use crate::store::{FileLock, IndexWrites, WriteError};
use crate::writer::{Flushed, IndexSource, SavedState, Writer, WriterError};

/// The lock whose holder is the user's indexer, beside the index folders it covers.
pub const INDEXER_LOCK: &str = "/priv/app.pubky/v1/index/indexer.lock";

/// How soon a user's folder should have what their index gained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Urgency {
    /// Something further out in their circle changed.
    Later,
    /// They or someone they follow changed something.
    Soon,
}

/// What the scheduler asks of the reader besides the indexes.
pub trait Changes: IndexSource {
    /// The users whose index gained entries since the last call, with how soon their folder should have them.
    fn take_changes(&self) -> HashMap<String, Urgency>;
    /// Whether reading the user's own homeserver is failing.
    fn reading_fails(&self, seed: &str) -> bool;
}

impl Changes for NookReader {
    fn take_changes(&self) -> HashMap<String, Urgency> {
        NookReader::take_changes(self)
    }

    fn reading_fails(&self, seed: &str) -> bool {
        NookReader::reading_fails(self, seed)
    }
}

#[derive(Debug, Clone)]
pub struct ScheduleOptions {
    /// How often the scheduler looks for work.
    pub tick: Duration,
    /// How long after a [`Urgency::Soon`] change the folder is written: changes close together share one write.
    pub soon: Duration,
    /// How long after a [`Urgency::Later`] change the folder is written.
    pub later: Duration,
    /// How often a user with no change has their delta checked for a fold.
    pub idle: Duration,
    /// Most flushes running at once. Lock calls don't count: a slow fold must not let a lock lapse.
    pub concurrency: usize,
    /// Lifetime asked for the indexer lock.
    pub lock_timeout: Duration,
    /// How often the indexer lock is refreshed, or asked for again while someone else holds it.
    pub lock_refresh: Duration,
}

impl Default for ScheduleOptions {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(1),
            soon: Duration::from_secs(5),
            later: Duration::from_secs(5 * 60),
            idle: Duration::from_secs(60 * 60),
            concurrency: 4,
            lock_timeout: Duration::from_secs(30),
            lock_refresh: Duration::from_secs(15),
        }
    }
}

/// The indexer lock of one user, as far as the Nook knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// The Nook holds it.
    Held,
    /// Someone else holds it, or the Nook let it go; it asks again.
    NotHeld,
    /// Their homeserver has no WebDAV locks: nobody can hold one.
    Unsupported,
    /// Their homeserver refused the Nook's grant.
    Denied,
}

struct Slot {
    /// Which slot of the user this is: a user added again gets a new one, and results of the old one's tasks are
    /// dropped.
    id: u64,
    files: Arc<dyn IndexWrites>,
    state: SavedState,
    /// The most urgent change waiting, and when the first of them came.
    dirty: Option<(Urgency, Instant)>,
    /// When the folder was last flushed or checked.
    checked: Instant,
    /// A flush runs.
    flushing: bool,
    lock: Option<FileLock>,
    lock_state: LockState,
    /// A lock call runs.
    locking: bool,
    /// When the lock is next refreshed or asked for.
    lock_at: Instant,
    /// Flushes that wrote a file, for tests and logs.
    writes: u64,
}

enum Done {
    Flushed {
        seed: String,
        slot: u64,
        /// The change the flush was for, kept again if it fails.
        taken: Option<(Urgency, Instant)>,
        state: SavedState,
        result: Result<Flushed, WriterError>,
    },
    Locked {
        seed: String,
        slot: u64,
        lock: Option<FileLock>,
        state: LockState,
    },
}

/// Flushes users' folders and holds their indexer locks, as the reader's changes ask.
pub struct Scheduler<S> {
    writer: Arc<Writer>,
    source: Arc<S>,
    options: ScheduleOptions,
    users: Mutex<BTreeMap<String, Slot>>,
    /// Users dropped because their homeserver refused the grant, not yet taken.
    revoked: Mutex<Vec<String>>,
    revoked_notify: Notify,
    next_slot: std::sync::atomic::AtomicU64,
    /// Flushes running per user, of any slot: a user added again waits for their old slot's to end.
    in_flight: Arc<Mutex<HashMap<String, usize>>>,
    flush_done: Arc<Notify>,
}

/// One running flush of a user, counted while it lives: dropping it, however the flush ends, uncounts it.
struct InFlight {
    seed: String,
    in_flight: Arc<Mutex<HashMap<String, usize>>>,
    done: Arc<Notify>,
}

impl InFlight {
    fn start(
        seed: &str,
        in_flight: &Arc<Mutex<HashMap<String, usize>>>,
        done: &Arc<Notify>,
    ) -> Self {
        *in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(seed.to_owned())
            .or_default() += 1;
        Self {
            seed: seed.to_owned(),
            in_flight: in_flight.clone(),
            done: done.clone(),
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = in_flight.get_mut(&self.seed) {
            *count -= 1;
            if *count == 0 {
                in_flight.remove(&self.seed);
            }
        }
        drop(in_flight);
        self.done.notify_waiters();
    }
}

impl<S: Changes + 'static> Scheduler<S> {
    pub fn new(writer: Arc<Writer>, source: Arc<S>, options: ScheduleOptions) -> Self {
        Self {
            writer,
            source,
            options,
            users: Mutex::new(BTreeMap::new()),
            revoked: Mutex::new(Vec::new()),
            revoked_notify: Notify::new(),
            next_slot: std::sync::atomic::AtomicU64::new(0),
            in_flight: Arc::default(),
            flush_done: Arc::default(),
        }
    }

    fn users(&self) -> MutexGuard<'_, BTreeMap<String, Slot>> {
        self.users
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Starts writing `seed`'s folder through `files`, once the source holds their index. Their generation is
    /// recovered from the folder first; a folder with no `hot` is folded at once.
    pub async fn add_user(
        &self,
        seed: &str,
        files: Arc<dyn IndexWrites>,
    ) -> Result<(), WriterError> {
        // Added again, as after enrolling again: the old slot starts nothing more, and its running flushes end before
        // the folder is read, so they can't write over what the new one writes.
        self.users().remove(seed);
        loop {
            let ended = self.flush_done.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            if self.flushes_of(seed) == 0 {
                break;
            }
            ended.await;
        }
        let state = self.writer.recover(files.as_ref(), seed).await?;
        let now = Instant::now();
        let dirty = (!state.hot_known).then_some((Urgency::Soon, now));
        let id = self
            .next_slot
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.users().insert(
            seed.to_owned(),
            Slot {
                id,
                files,
                state,
                dirty,
                checked: now,
                flushing: false,
                lock: None,
                lock_state: LockState::NotHeld,
                locking: false,
                lock_at: now,
                writes: 0,
            },
        );
        Ok(())
    }

    fn flushes_of(&self, seed: &str) -> usize {
        self.in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(seed)
            .copied()
            .unwrap_or(0)
    }

    /// Stops writing `seed`'s folder. A lock held is left to lapse, and a flush that runs finishes unrecorded.
    pub fn remove_user(&self, seed: &str) {
        self.users().remove(seed);
    }

    /// The users dropped because their homeserver refused the grant since the last call.
    pub fn take_revoked(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .revoked
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// Waits until a user is dropped because their homeserver refused the grant.
    pub async fn revoked_notified(&self) {
        self.revoked_notify.notified().await;
    }

    /// Drops `seed`, whose homeserver refused the grant, and reports them.
    fn revoke(&self, users: &mut BTreeMap<String, Slot>, seed: &str) {
        if users.remove(seed).is_some() {
            warn!(seed, "The homeserver refused the grant; no longer writing");
            self.revoked
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(seed.to_owned());
            self.revoked_notify.notify_one();
        }
    }

    /// The state of `seed`'s indexer lock.
    pub fn lock_state(&self, seed: &str) -> Option<LockState> {
        self.users().get(seed).map(|slot| slot.lock_state)
    }

    /// Whether a write of `seed`'s folder runs, or one is due within the [`Urgency::Soon`] delay.
    pub fn writing_soon(&self, seed: &str) -> bool {
        self.users()
            .get(seed)
            .is_some_and(|slot| slot.flushing || matches!(slot.dirty, Some((Urgency::Soon, _))))
    }

    /// How many flushes of `seed`'s folder wrote a file.
    /// The reader's change count `seed`'s folder holds up to ([`SavedState::written_seq`]).
    pub fn written_seq(&self, seed: &str) -> Option<u64> {
        self.users().get(seed).map(|slot| slot.state.written_seq)
    }

    pub fn writes(&self, seed: &str) -> Option<u64> {
        self.users().get(seed).map(|slot| slot.writes)
    }

    /// Runs until `shutdown` turns true, then writes what is waiting and lets the locks go.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) {
        let mut running: JoinSet<Done> = JoinSet::new();
        while !*shutdown.borrow() {
            self.absorb();
            self.start(&mut running);
            tokio::select! {
                Some(done) = running.join_next() => self.finish(done),
                () = tokio::time::sleep(self.options.tick) => {}
                _ = shutdown.changed() => {}
            }
        }
        while let Some(done) = running.join_next().await {
            self.finish(done);
        }
        self.absorb();
        self.close().await;
    }

    /// Takes the reader's changes into the users' slots.
    fn absorb(&self) {
        let changes = self.source.take_changes();
        if changes.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut users = self.users();
        for (seed, urgency) in changes {
            if let Some(slot) = users.get_mut(&seed) {
                slot.dirty = Some(match slot.dirty {
                    Some((noted, since)) => (noted.max(urgency), since),
                    None => (urgency, now),
                });
            }
        }
    }

    fn due(&self, slot: &Slot, now: Instant) -> bool {
        match slot.dirty {
            Some((Urgency::Soon, since)) => now >= since + self.options.soon,
            Some((Urgency::Later, since)) => now >= since + self.options.later,
            // A delta waiting to fold is checked hourly; flushing an unchanged index writes only a fold that is due.
            None => slot.state.since.is_some() && now >= slot.checked + self.options.idle,
        }
    }

    /// Starts the flushes that are due, up to the concurrency, and every lock call that is due.
    fn start(&self, running: &mut JoinSet<Done>) {
        let now = Instant::now();
        let mut users = self.users();
        let mut flushes = users.values().filter(|slot| slot.flushing).count();
        for (seed, slot) in users.iter_mut() {
            if flushes < self.options.concurrency && !slot.flushing && self.due(slot, now) {
                flushes += 1;
                slot.flushing = true;
                let taken = slot.dirty.take();
                slot.checked = now;
                let (writer, source, files, seed, mut state, id) = (
                    self.writer.clone(),
                    self.source.clone(),
                    slot.files.clone(),
                    seed.clone(),
                    slot.state.clone(),
                    slot.id,
                );
                let counted = InFlight::start(&seed, &self.in_flight, &self.flush_done);
                running.spawn(async move {
                    let _counted = counted;
                    let result = writer
                        .flush(
                            files.as_ref(),
                            source.as_ref(),
                            &seed,
                            &mut state,
                            true,
                            now_ms(),
                        )
                        .await;
                    Done::Flushed {
                        seed,
                        slot: id,
                        taken,
                        state,
                        result,
                    }
                });
            }
            if !slot.locking && slot.lock_state != LockState::Unsupported && now >= slot.lock_at {
                slot.locking = true;
                slot.lock_at = now + self.options.lock_refresh;
                let fails = self.source.reading_fails(seed);
                let (files, seed, held, timeout, id) = (
                    slot.files.clone(),
                    seed.clone(),
                    slot.lock.take(),
                    self.options.lock_timeout,
                    slot.id,
                );
                running.spawn(async move {
                    let (lock, state) = keep_lock(files.as_ref(), held, fails, timeout).await;
                    Done::Locked {
                        seed,
                        slot: id,
                        lock,
                        state,
                    }
                });
            }
        }
    }

    fn finish(&self, done: Result<Done, tokio::task::JoinError>) {
        let done = match done {
            Ok(done) => done,
            Err(error) => {
                warn!(%error, "A scheduled task failed");
                return;
            }
        };
        let mut users = self.users();
        match done {
            Done::Flushed {
                seed,
                slot: id,
                taken,
                state,
                result,
            } => {
                // A slot replaced since the flush started (the user was added again) ignores its result.
                let Some(slot) = users.get_mut(&seed).filter(|slot| slot.id == id) else {
                    return;
                };
                if matches!(result, Err(WriterError::Write(WriteError::Denied(_)))) {
                    self.revoke(&mut users, &seed);
                    return;
                }
                slot.flushing = false;
                slot.state = state;
                let ended = result.is_ok();
                match result {
                    Ok(Flushed::Unchanged) => {}
                    Ok(flushed) => {
                        slot.writes += 1;
                        debug!(seed, ?flushed, "Folder written");
                    }
                    Err(error) => {
                        if matches!(error, WriterError::Unknown(_)) {
                            debug!(seed, "The reader does not hold the index yet; trying again");
                        } else if matches!(error, WriterError::LeavesLeft(_)) {
                            debug!(seed, %error, "Trying the fold again");
                        } else {
                            warn!(seed, %error, "Writing the folder failed; trying again");
                        }
                        // Tried again after its tier's delay, counted from now: a homeserver refusing writes is not
                        // asked again at once, and the users after this one get the flush slots meanwhile.
                        let urgency = taken.map_or(Urgency::Later, |(urgency, _)| urgency);
                        let urgency = slot.dirty.map_or(urgency, |(noted, _)| noted.max(urgency));
                        slot.dirty = Some((urgency, Instant::now()));
                    }
                }
                // A folder still without `hot`, or whose fold waits for the whole circle, is flushed again: soon while
                // the reader has yet to try a member, which no change may announce (one with no data), later when the
                // fold itself stopped. A failed fold ends as a delta, so only `fold_waits` says the reader is the wait.
                if (!slot.state.hot_known || slot.state.fold_waits) && slot.dirty.is_none() {
                    let urgency = if ended && slot.state.fold_waits {
                        Urgency::Soon
                    } else {
                        Urgency::Later
                    };
                    slot.dirty = Some((urgency, Instant::now()));
                }
            }
            Done::Locked {
                seed,
                slot: id,
                lock,
                state,
            } => {
                let Some(slot) = users.get_mut(&seed).filter(|slot| slot.id == id) else {
                    return;
                };
                if state == LockState::Denied {
                    self.revoke(&mut users, &seed);
                    return;
                }
                slot.locking = false;
                if state != slot.lock_state {
                    info!(seed, ?state, "Indexer lock");
                }
                slot.lock = lock;
                slot.lock_state = state;
            }
        }
    }

    /// Writes what is waiting, without folding, and lets the locks go.
    async fn close(&self) {
        let waiting: Vec<(String, Arc<dyn IndexWrites>, SavedState)> = self
            .users()
            .iter_mut()
            .filter_map(|(seed, slot)| {
                slot.dirty.take()?;
                Some((seed.clone(), slot.files.clone(), slot.state.clone()))
            })
            .collect();
        for (seed, files, mut state) in waiting {
            if let Err(error) = self
                .writer
                .flush(
                    files.as_ref(),
                    self.source.as_ref(),
                    &seed,
                    &mut state,
                    false,
                    now_ms(),
                )
                .await
            {
                warn!(seed, %error, "Writing the folder at shutdown failed");
            }
        }
        let held: Vec<(Arc<dyn IndexWrites>, FileLock)> = self
            .users()
            .values_mut()
            .filter_map(|slot| Some((slot.files.clone(), slot.lock.take()?)))
            .collect();
        for (files, lock) in held {
            let _ = files.unlock(&lock).await;
        }
    }
}

/// One step of the indexer lock: refresh it, ask for it, or let it go while reading fails.
async fn keep_lock(
    files: &dyn IndexWrites,
    held: Option<FileLock>,
    reading_fails: bool,
    timeout: Duration,
) -> (Option<FileLock>, LockState) {
    if reading_fails {
        if let Some(lock) = held {
            let _ = files.unlock(&lock).await;
        }
        return (None, LockState::NotHeld);
    }
    if let Some(mut lock) = held {
        match files.refresh_lock(&mut lock, timeout).await {
            Ok(()) => return (Some(lock), LockState::Held),
            Err(WriteError::Denied(_)) => return (None, LockState::Denied),
            Err(error) => debug!(%error, "The indexer lock was lost; asking again"),
        }
    }
    match files.lock(INDEXER_LOCK, timeout).await {
        Ok(lock) => (Some(lock), LockState::Held),
        Err(WriteError::LocksUnsupported) => (None, LockState::Unsupported),
        Err(WriteError::Denied(_)) => (None, LockState::Denied),
        Err(error) => {
            debug!(%error, "The indexer lock is held elsewhere or failed; asking again");
            (None, LockState::NotHeld)
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}
