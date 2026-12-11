//! The writer: each user's index, saved into their own storage as the folder pubky-app reads and writes (pubky-app
//! `savedIndex.ts` and `savedIndex.write.ts`; layout in [`crate::index::layout`]).
//!
//! The Nook writes its own delta, `d/<writer id>`, with what the shared files lack. Once the delta outgrows
//! [`WriterOptions::delta_fold_bytes`], its oldest change is a day old, or the folder has no `hot`, it folds instead:
//! it locks `hot`, takes in `hot`, the packs the deltas not folded yet touch and every other writer's delta, writes
//! each pack their authors fall in under the pack's own lock, then `hot` naming the deltas it folded, and deletes the
//! deltas folded long ago. Every file is a set of valid runs, so any set of files a reader finds merges into a
//! truthful index; a lock keeps work from being lost, never truth. A file the Nook cannot read is never written over:
//! the fold stops and the delta keeps the changes.
//!
//! Every file is decoded again before it is written: every device refuses a file it cannot read, and a fold never
//! writes over one, so a bad `hot` would stop every fold of the folder for good.

mod budget;
mod known;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use tracing::{debug, info, warn};

pub use budget::fit_to_budget;
pub use known::{kept_of, unknown_runs, Known, KnownScopes};

use crate::index::layout::{
    bucket_of, delta_path, folder_of, full_path, hot_path, is_saved_group, pack_path, SOCIAL_GROUPS,
};
use crate::index::{
    decode, encode, Cursor, Folded, HomeserverRow, IndexFile, IndexFileError, Member, Pack, Part,
    Resolved, Run,
};
use crate::reader::{dated_micros, Clock, ACTIVITY_GROUP};
use crate::store::{FileLock, IndexWrites, ScopeKey, WriteError, GRAPH_GROUP};

const MB: usize = 1024 * 1024;
const KB: usize = 1024;
/// A delta whose oldest change is this old is folded (ms).
const FOLD_AGE_MS: u64 = 24 * 60 * 60 * 1000;
/// With packs, the fewest dated records of hops 0 and 1 `hot` keeps the activity back to: a first screen.
const HOT_MIN_RECORDS: usize = 20;
/// With packs, `hot` keeps the activity of hops 0 and 1 back to the time of their newest this many dated records.
const HOT_DATED_RECORDS: usize = 100;

/// Sizes that shape the folder: pubky-app's, for a folder of pointers without content.
#[derive(Debug, Clone)]
pub struct WriterOptions {
    /// Largest the whole folder aims for.
    pub budget: usize,
    /// `hot` holds the whole index while it fits in this; past it the authors spread over packs.
    pub hot_max_bytes: usize,
    /// A pack this large on average doubles the packs.
    pub pack_split_bytes: usize,
    /// A pack this small on average halves the packs, down to `first_shards`.
    pub pack_merge_bytes: usize,
    /// Packs when the index first outgrows `hot`.
    pub first_shards: u64,
    /// A delta past this is folded instead of written.
    pub delta_fold_bytes: usize,
    /// What the budget keeps for each writer's delta.
    pub delta_max_bytes: usize,
    /// Lifetime asked for a lock.
    pub lock_timeout: Duration,
    /// How often a fold refreshes each lock it holds.
    pub lock_refresh: Duration,
    /// Another writer's delta that was folded and not written for this long is deleted by a fold (ms).
    pub expiry_ms: u64,
}

impl Default for WriterOptions {
    fn default() -> Self {
        Self {
            budget: 8 * MB,
            hot_max_bytes: MB,
            pack_split_bytes: 512 * KB,
            pack_merge_bytes: 128 * KB,
            first_shards: 4,
            delta_fold_bytes: 48 * KB,
            delta_max_bytes: 64 * KB,
            lock_timeout: Duration::from_secs(30),
            lock_refresh: Duration::from_secs(10),
            expiry_ms: 30 * 24 * 60 * 60 * 1000,
        }
    }
}

/// What the writer writes a user's files from: their index as the reader holds it.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub seed: String,
    pub hops: u64,
    pub window_days: f64,
    /// The circle, with each member's hop, the seed at 0.
    pub members: BTreeMap<String, u64>,
    pub resolved: BTreeMap<String, Resolved>,
    /// Per homeserver, the log its runs were read from and the highest event read there.
    pub homeservers: BTreeMap<String, HomeserverRow>,
    /// The members' scopes, and the leaves kept.
    pub scopes: BTreeMap<ScopeKey, Vec<Run>>,
    pub clocks: BTreeMap<String, Clock>,
    /// Leaves the source dropped that the files may still hold: a fold is due, and rewrites the files of their authors.
    pub dropped: BTreeSet<ScopeKey>,
    /// Every member is read (their graph whole, their activity to the window), or was tried and could not be. Only then
    /// may `hot` name the circle, as pubky-app folds only after a scope sync: its loader takes `hot`'s members over any
    /// delta's.
    pub whole: bool,
    /// The source's count of the user's changes when it was taken: a write of it holds every change up to here.
    pub seq: u64,
}

impl Snapshot {
    fn epoch_of(&self, homeserver: &str) -> &str {
        self.homeservers
            .get(homeserver)
            .map_or("", |row| row.epoch.as_str())
    }

    /// Per scope `holds` picks, all of it as held: what a file of them holds.
    fn known_of(&self, holds: impl Fn(&ScopeKey) -> bool) -> KnownScopes {
        self.scopes
            .iter()
            .filter(|(key, _)| holds(key))
            .filter_map(|(key, runs)| {
                Some((
                    key.clone(),
                    Known::of(self.epoch_of(&key.homeserver), runs)?,
                ))
            })
            .collect()
    }

    fn runs_of(&self, holds: impl Fn(&ScopeKey) -> bool) -> Vec<Run> {
        self.scopes
            .iter()
            .filter(|(key, _)| holds(key))
            .flat_map(|(_, runs)| runs.iter().cloned())
            .collect()
    }
}

/// What taking files into a user's index did.
#[derive(Debug, Default)]
pub struct TakenIn {
    /// Per file, whether all its runs went in.
    pub applied: Vec<bool>,
    /// Whether a file waits for a mark the homeserver did not answer: a fold would write over its runs.
    pub pending: bool,
}

/// The users' indexes the writer writes from, and takes the folder's files into.
#[async_trait]
pub trait IndexSource: Send + Sync {
    /// `seed`'s index as held now, `None` for a user it does not hold.
    fn snapshot(&self, seed: &str) -> Option<Snapshot>;
    /// Takes the runs of `files`, of `seed`'s folder, into their index, each homeserver's after its mark is checked.
    async fn take_in(&self, seed: &str, files: &[IndexFile]) -> TakenIn;
    /// A fold rewrote the files of `dropped` (a snapshot's [`Snapshot::dropped`]) without them.
    fn dropped_written(&self, _seed: &str, _dropped: &BTreeSet<ScopeKey>) {}
}

/// What the Nook knows of one user's folder.
#[derive(Debug, Clone, Default)]
pub struct SavedState {
    /// Generation of the last delta written.
    pub gen: u64,
    /// Generation of the delta folded when it last folded.
    pub base_gen: u64,
    /// When the oldest change still waiting for a fold went into the delta (ms).
    pub since: Option<u64>,
    /// Per scope, what the shared files hold as far as the Nook knows: its delta carries the rest.
    pub base: KnownScopes,
    /// Per scope, what the delta of generation `gen` carries with the base.
    pub sent: KnownScopes,
    /// Whether the Nook found `hot`: a fold that then finds it missing cannot read it.
    pub hot_known: bool,
    /// The members `hot` names, when known. pubky-app's loader takes them over any delta's, so a circle that changed
    /// since is folded: a new follow in the delta alone would reach no device.
    pub hot_members: Option<BTreeSet<String>>,
    /// A fold is due but waits for the reader to read the whole circle, which no change may announce (a member with no
    /// data): the flush is tried again soon.
    pub fold_waits: bool,
    /// The source's change count ([`Snapshot::seq`]) the files hold up to: that of the last flush that ended.
    pub written_seq: u64,
}

/// What a flush did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flushed {
    Unchanged,
    Delta,
    Folded,
}

#[derive(Debug, thiserror::Error)]
pub enum WriterError {
    /// A shared file the Nook cannot read, which a fold must not write over.
    #[error("the fold stopped: {0} cannot be read")]
    Refused(String),
    #[error(transparent)]
    Write(#[from] WriteError),
    #[error(transparent)]
    Format(#[from] IndexFileError),
    #[error("{0} is not held")]
    Unknown(String),
    /// The shared files the fold took in name a member the reader has not read whole yet.
    #[error("the circle is not read whole yet")]
    NotWhole,
    /// The folder could not be listed: a fold cannot tell what it holds.
    #[error("listing the folder failed: {0}")]
    Listing(anyhow::Error),
    /// Leaves the files still hold wait for a fold that did not happen (another writer folds, or it stopped): the
    /// flush is tried again until one does.
    #[error("{0} dropped leaves wait for a fold")]
    LeavesLeft(usize),
}

/// A file read from the folder.
enum ReadFile {
    Missing,
    /// It did not decode, or is not the file its path names.
    Bad,
    /// Of another format version.
    Unsupported,
    /// The read failed: the file may be there.
    Unanswered,
    File(Box<IndexFile>, usize),
}

/// Writes users' folders as the writer `writer_id`.
pub struct Writer {
    pub writer_id: String,
    pub options: WriterOptions,
}

/// One fold's view of the folder.
struct Fold<'a> {
    writer: &'a Writer,
    files: &'a dyn IndexWrites,
    source: &'a dyn IndexSource,
    seed: &'a str,
    folder: String,
    now: u64,
}

impl Writer {
    pub fn new(writer_id: impl Into<String>, options: WriterOptions) -> Self {
        Self {
            writer_id: writer_id.into(),
            options,
        }
    }

    fn folder() -> String {
        full_path(&folder_of(&SOCIAL_GROUPS))
    }

    /// What the folder says of the Nook's own writing, as it starts: its generations only grow, so a delta it writes
    /// is never taken for one a fold already took, though it keeps no state between runs. A read that fails, or a
    /// `hot` or delta of a newer format, may hide a higher generation: it errs, and the user waits for a retry. A file
    /// that does not decode counts as missing, since no writer could take its generation either.
    pub async fn recover(
        &self,
        files: &dyn IndexWrites,
        seed: &str,
    ) -> Result<SavedState, WriterError> {
        let folder = Self::folder();
        let mut state = SavedState::default();
        let hot = hot_path(&folder);
        match read_file(files, &hot, seed, |part| matches!(part, Part::Hot { .. })).await {
            ReadFile::File(file, _) => {
                state.hot_known = true;
                state.hot_members = Some(
                    file.members
                        .iter()
                        .map(|member| member.user.clone())
                        .collect(),
                );
                if let Part::Hot { folded, .. } = &file.part {
                    if let Some(mine) = folded.iter().find(|folded| folded.writer == self.writer_id)
                    {
                        state.gen = mine.gen;
                        state.base_gen = mine.gen;
                    }
                }
            }
            ReadFile::Unanswered | ReadFile::Unsupported => return Err(WriterError::Refused(hot)),
            // The fold refuses it: the delta keeps every change.
            ReadFile::Bad => state.hot_known = true,
            ReadFile::Missing => {}
        }
        let own = delta_path(&folder, &self.writer_id);
        match read_file(files, &own, seed, |part| matches!(part, Part::Delta { .. })).await {
            ReadFile::File(delta, _) => {
                if let Part::Delta { gen, .. } = delta.part {
                    if gen > state.gen {
                        state.gen = gen;
                        state.since = Some(delta.written_at);
                    }
                }
            }
            ReadFile::Unanswered | ReadFile::Unsupported => return Err(WriterError::Refused(own)),
            ReadFile::Bad | ReadFile::Missing => {}
        }
        Ok(state)
    }

    /// Writes what changed since the shared files: as the delta, or with `may_fold` as a fold when the delta outgrew
    /// [`WriterOptions::delta_fold_bytes`], its oldest change is a day old, or the folder has no `hot`. A fold that
    /// cannot finish, whatever stops it, writes the delta.
    pub async fn flush(
        &self,
        files: &dyn IndexWrites,
        source: &dyn IndexSource,
        seed: &str,
        state: &mut SavedState,
        may_fold: bool,
        now: u64,
    ) -> Result<Flushed, WriterError> {
        let snap = source
            .snapshot(seed)
            .ok_or_else(|| WriterError::Unknown(seed.to_owned()))?;
        let (model, sent) = self.delta_of(&snap, state, now);
        let bytes = if model.runs.is_empty() {
            None
        } else {
            Some(encode(&model)?)
        };
        let circle_moved = state
            .hot_members
            .as_ref()
            .is_some_and(|named| !named.iter().eq(snap.members.keys()));
        let due = !state.hot_known
            || circle_moved
            || !snap.dropped.is_empty()
            || bytes
                .as_ref()
                .is_some_and(|bytes| bytes.len() > self.options.delta_fold_bytes)
            || state
                .since
                .is_some_and(|since| now.saturating_sub(since) >= FOLD_AGE_MS);
        // Before the circle is read, `hot` would name the seed alone and hide the delta's members from every device.
        state.fold_waits = may_fold && due && !snap.whole;
        if may_fold && due && snap.whole {
            let fold = Fold {
                writer: self,
                files,
                source,
                seed,
                folder: Self::folder(),
                now,
            };
            match fold.run(state).await {
                Ok(Some(folded)) => {
                    *state = SavedState {
                        written_seq: snap.seq,
                        ..folded
                    };
                    if !snap.dropped.is_empty() {
                        // The fold holds all of the Nook's delta, which may still hold a dropped leaf: pubky-app reads
                        // every delta, folded or not, and refuses one holding a leaf.
                        let own = delta_path(&Self::folder(), &self.writer_id);
                        if let Err(error) = files.delete(&own).await {
                            debug!(seed, %error, "Deleting the folded delta failed; trying again");
                            return Err(WriterError::LeavesLeft(snap.dropped.len()));
                        }
                    }
                    source.dropped_written(seed, &snap.dropped);
                    return Ok(Flushed::Folded);
                }
                Ok(None) => debug!(seed, "Another writer folds; writing the delta"),
                Err(WriterError::NotWhole) => {
                    state.fold_waits = true;
                    debug!(
                        seed,
                        "The shared files name a member not read yet; writing the delta"
                    );
                }
                Err(error) => warn!(seed, %error, "The fold stopped; writing the delta"),
            }
        }
        let written = self.write_delta(files, state, bytes, sent, now).await?;
        state.written_seq = snap.seq;
        // Only a fold takes dropped leaves out of the files: nothing else would try again while the user is quiet.
        if may_fold && !snap.dropped.is_empty() {
            return Err(WriterError::LeavesLeft(snap.dropped.len()));
        }
        Ok(written)
    }

    /// Writes the delta when it carries something the one on the homeserver lacks.
    async fn write_delta(
        &self,
        files: &dyn IndexWrites,
        state: &mut SavedState,
        bytes: Option<Vec<u8>>,
        sent: KnownScopes,
        now: u64,
    ) -> Result<Flushed, WriterError> {
        let Some(bytes) = bytes else {
            return Ok(Flushed::Unchanged);
        };
        // The delta on the homeserver already carries all of it.
        if state.gen > 0 && sent == state.sent {
            return Ok(Flushed::Unchanged);
        }
        // The generation is spent before the write: a write that fails skips a number, and one number is never written
        // twice with different runs, which a fold that folded the first would take for the same delta.
        state.gen += 1;
        put(
            files,
            &delta_path(&Self::folder(), &self.writer_id),
            &bytes,
            None,
        )
        .await?;
        state.since = state.since.or(Some(now));
        state.sent = sent;
        Ok(Flushed::Delta)
    }

    /// The delta: per scope what the base lacks, and per scope it carries, all of it as held.
    fn delta_of(&self, snap: &Snapshot, state: &SavedState, now: u64) -> (IndexFile, KnownScopes) {
        let mut runs = Vec::new();
        let mut users = BTreeSet::new();
        let mut sent = KnownScopes::new();
        for (key, scope) in &snap.scopes {
            let epoch = snap.epoch_of(&key.homeserver);
            let unknown = unknown_runs(state.base.get(key), epoch, scope);
            let Some(known) = Known::of(epoch, scope) else {
                continue;
            };
            if unknown.is_empty() {
                continue;
            }
            users.insert(key.author.as_str());
            runs.extend(unknown);
            sent.insert(key.clone(), known);
        }
        let part = Part::Delta {
            gen: state.gen + 1,
            base: state.base_gen,
        };
        (self.model_of(part, snap, &users, runs, now), sent)
    }

    /// A file of `runs`, with the member rows of `users` who are members (a leaf's author is not) and the row of every
    /// homeserver its runs name.
    fn model_of(
        &self,
        part: Part,
        snap: &Snapshot,
        users: &BTreeSet<&str>,
        runs: Vec<Run>,
        now: u64,
    ) -> IndexFile {
        let members = users
            .iter()
            .filter(|user| snap.members.contains_key(**user))
            .map(|user| Member {
                user: (*user).to_owned(),
                hop: snap.members.get(*user).copied().unwrap_or(0),
                resolved: snap.resolved.get(*user).cloned(),
            })
            .collect();
        let named: BTreeSet<&str> = runs.iter().map(|run| run.homeserver.as_str()).collect();
        let homeservers = named
            .into_iter()
            .map(|homeserver| {
                snap.homeservers
                    .get(homeserver)
                    .cloned()
                    .unwrap_or_else(|| HomeserverRow {
                        homeserver: homeserver.to_owned(),
                        epoch: String::new(),
                        mark: None,
                    })
            })
            .collect();
        IndexFile {
            part,
            writer: self.writer_id.clone(),
            written_at: now,
            seed: snap.seed.clone(),
            hops: snap.hops,
            window_days: snap.window_days,
            members,
            homeservers,
            runs,
        }
    }

    /// `hot`, and while it holds the whole index, per scope what it holds. With packs it holds at most
    /// `hot_max_bytes`: the members, the directory and the folded generations always, the seed's own scopes whole,
    /// then the activity of hop 1 back to the time of the newest `HOT_DATED_RECORDS` dated records of hops 0 and 1,
    /// halved while over the bound down to `HOT_MIN_RECORDS`, and the graphs of hop 1 while they fit, the largest left
    /// out first. What it leaves out is in the packs.
    fn hot_of(
        &self,
        snap: &Snapshot,
        part: Part,
        now: u64,
    ) -> Result<(IndexFile, Option<KnownScopes>), WriterError> {
        let users: BTreeSet<&str> = snap.members.keys().map(String::as_str).collect();
        let shards = match &part {
            Part::Hot { shards, .. } => *shards,
            _ => 0,
        };
        if shards == 0 {
            // The whole index: the circle's scopes and the leaves.
            let model = self.model_of(part, snap, &users, snap.runs_of(|_| true), now);
            return Ok((model, Some(snap.known_of(|_| true))));
        }
        let near: BTreeSet<&str> = snap
            .members
            .iter()
            .filter(|(_, &hop)| hop <= 1)
            .map(|(user, _)| user.as_str())
            .collect();
        let scopes: Vec<(&ScopeKey, &Vec<Run>)> = snap
            .scopes
            .iter()
            .filter(|(key, _)| near.contains(key.author.as_str()))
            .collect();
        let mut left: BTreeSet<&ScopeKey> = BTreeSet::new();
        let build = |records: usize, left: &BTreeSet<&ScopeKey>| {
            let cut = cut_of(snap, &scopes, records);
            let runs: Vec<Run> = scopes
                .iter()
                .filter(|(key, _)| !left.contains(key))
                .flat_map(|(key, runs)| {
                    let cutoff = (key.group == ACTIVITY_GROUP)
                        .then(|| cut.get(&key.homeserver))
                        .flatten();
                    match cutoff {
                        Some(&cutoff) => crate::index::merge::evict_below(runs, Cursor(cutoff))
                            .unwrap_or_else(|_| (*runs).clone()),
                        None => (*runs).clone(),
                    }
                })
                .collect();
            let mut part = part.clone();
            if let Part::Hot { cut: hot_cut, .. } = &mut part {
                *hot_cut = cut
                    .iter()
                    .map(|(homeserver, &cursor)| crate::index::Cut {
                        homeserver: homeserver.clone(),
                        cursor: Cursor(cursor),
                    })
                    .collect();
            }
            self.model_of(part, snap, &users, runs, now)
        };
        let mut records = HOT_DATED_RECORDS;
        let mut model = build(records, &left);
        let mut bytes = encode(&model)?.len();
        while bytes > self.options.hot_max_bytes && records > HOT_MIN_RECORDS {
            records = HOT_MIN_RECORDS.max(records / 2);
            model = build(records, &left);
            bytes = encode(&model)?.len();
        }
        let mut graphs: Vec<(&ScopeKey, usize)> = scopes
            .iter()
            .filter(|(key, _)| {
                key.group == GRAPH_GROUP && snap.members.get(&key.author) == Some(&1)
            })
            .map(|(key, runs)| (*key, runs.iter().map(|run| run.entries.len()).sum()))
            .collect();
        graphs.sort_by_key(|graph| std::cmp::Reverse(graph.1));
        // Each round leaves out the largest graphs worth the excess by their share of the entries, then measures again.
        while bytes > self.options.hot_max_bytes && left.len() < graphs.len() {
            let entries: usize = model.runs.iter().map(|run| run.entries.len()).sum();
            let mut excess =
                (bytes - self.options.hot_max_bytes) as f64 * entries as f64 / bytes as f64;
            for (key, size) in &graphs {
                if excess <= 0.0 {
                    break;
                }
                if left.insert(key) {
                    excess -= *size as f64;
                }
            }
            model = build(records, &left);
            bytes = encode(&model)?.len();
        }
        Ok((model, None))
    }

    /// The packs after a fold: 0 while the whole index fits in `hot`, doubled or halved as the mean pack grows.
    fn shards_after(
        &self,
        shards: u64,
        whole_bytes: Option<usize>,
        packs: &[Pack],
        hot_bytes: usize,
    ) -> u64 {
        let o = &self.options;
        if shards == 0 {
            let Some(whole) = whole_bytes.filter(|&whole| whole > o.hot_max_bytes) else {
                return 0;
            };
            let mut next = o.first_shards;
            while whole as u64 / next > o.pack_split_bytes as u64 {
                next *= 2;
            }
            return next;
        }
        let total: u64 = packs.iter().map(|pack| pack.bytes).sum();
        if total + hot_bytes as u64 <= o.hot_max_bytes as u64 / 2 {
            return 0;
        }
        let mut next = shards;
        while total / next > o.pack_split_bytes as u64 {
            next *= 2;
        }
        if next == shards && total / shards < o.pack_merge_bytes as u64 && shards > o.first_shards {
            next = shards / 2;
        }
        next
    }
}

/// Per homeserver, the cursor its clock places at the time of the newest `records` dated records of the windowed
/// scopes: `hot` keeps the activity above one time for all its authors, so a feed stops above the latest start of
/// its authors' histories. None with fewer records.
fn cut_of(
    snap: &Snapshot,
    scopes: &[(&ScopeKey, &Vec<Run>)],
    records: usize,
) -> BTreeMap<String, u64> {
    let mut times: Vec<i64> = scopes
        .iter()
        .filter(|(key, _)| key.group == ACTIVITY_GROUP)
        .flat_map(|(_, runs)| runs.iter().flat_map(|run| &run.entries))
        .filter(|entry| entry.is_record())
        .filter_map(|entry| dated_micros(entry.path()))
        .collect();
    let mut cut = BTreeMap::new();
    if records == 0 || times.len() < records {
        return cut;
    }
    times.sort_unstable_by(|a, b| b.cmp(a));
    // pubky-app dates in ms: the same time, to the ms.
    let at = times[records - 1] / 1000 * 1000;
    let homeservers: BTreeSet<&str> = scopes
        .iter()
        .map(|(key, _)| key.homeserver.as_str())
        .collect();
    for homeserver in homeservers {
        if let Some(placed) = snap
            .clocks
            .get(homeserver)
            .and_then(|clock| clock.cutoff(at))
        {
            cut.insert(homeserver.to_owned(), placed);
        }
    }
    cut
}

impl Fold<'_> {
    fn hot(&self) -> String {
        hot_path(&self.folder)
    }

    /// One fold, holding the lock on `hot` throughout so folds of the folder run one at a time. `None` when another
    /// writer folds.
    async fn run(&self, state: &SavedState) -> Result<Option<SavedState>, WriterError> {
        let lock = match self
            .files
            .lock(&self.hot(), self.writer.options.lock_timeout)
            .await
        {
            Ok(lock) => lock,
            Err(WriteError::Locked(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let result = self.holding(&lock, self.fold(state, &lock)).await;
        if let Err(error) = self.files.unlock(&lock).await {
            debug!(%error, "Releasing the lock on hot failed; it lapses");
        }
        result.map(Some)
    }

    /// Runs `work` while refreshing `lock` every `lock_refresh`. A refresh that fails lets the lock lapse: a write
    /// under it is then refused, and nothing lands.
    async fn holding<T>(&self, lock: &FileLock, work: impl std::future::Future<Output = T>) -> T {
        let refresh = async {
            let mut held = lock.clone();
            loop {
                tokio::time::sleep(self.writer.options.lock_refresh).await;
                if let Err(error) = self
                    .files
                    .refresh_lock(&mut held, self.writer.options.lock_timeout)
                    .await
                {
                    debug!(path = held.path(), %error, "Refreshing a lock failed");
                }
            }
        };
        tokio::select! {
            out = work => out,
            () = refresh => unreachable!("the refresh loop never ends"),
        }
    }

    async fn read(&self, path: &str, expected: impl Fn(&Part) -> bool) -> ReadFile {
        read_file(self.files, path, self.seed, expected).await
    }

    /// Takes `files` in; one whose runs wait for a mark stops the fold, which would write over them.
    async fn take_in(&self, files: &[IndexFile]) -> Result<Vec<bool>, WriterError> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let taken = self.source.take_in(self.seed, files).await;
        if taken.pending {
            return Err(WriterError::Refused(
                "a file the fold takes in could not be checked".into(),
            ));
        }
        Ok(taken.applied)
    }

    fn snapshot(&self) -> Result<Snapshot, WriterError> {
        self.source
            .snapshot(self.seed)
            .ok_or_else(|| WriterError::Unknown(self.seed.to_owned()))
    }

    /// Takes in a pack; one the listing shows that it cannot read stops the fold, which would lose what it holds.
    async fn take_in_pack(&self, path: &str, listed: &BTreeSet<String>) -> Result<(), WriterError> {
        let Some((shards, bucket)) = pack_of_path(&self.folder, path) else {
            return Err(WriterError::Refused(path.to_owned()));
        };
        match self
            .read(path, |part| *part == Part::Pack { shards, bucket })
            .await
        {
            ReadFile::File(file, _) => {
                self.take_in(&[*file]).await?;
                Ok(())
            }
            ReadFile::Missing if !listed.contains(path) => Ok(()),
            _ => Err(WriterError::Refused(path.to_owned())),
        }
    }

    async fn fold(
        &self,
        state: &SavedState,
        hot_lock: &FileLock,
    ) -> Result<SavedState, WriterError> {
        let options = &self.writer.options;
        let hot_path = self.hot();
        let hot = self
            .read(&hot_path, |part| matches!(part, Part::Hot { .. }))
            .await;
        let listing = self
            .files
            .list_all(&self.folder)
            .await
            .map_err(WriterError::Listing)?;
        let listed: BTreeSet<String> = listing.iter().cloned().collect();
        let (previous, hot_bytes) = match hot {
            ReadFile::Bad | ReadFile::Unsupported | ReadFile::Unanswered => {
                return Err(WriterError::Refused(hot_path))
            }
            ReadFile::Missing if state.hot_known || listed.contains(&hot_path) => {
                return Err(WriterError::Refused(hot_path))
            }
            ReadFile::Missing => (None, 0),
            ReadFile::File(file, bytes) => (Some(file), bytes),
        };
        let own = delta_path(&self.folder, &self.writer.writer_id);
        let delta_dir = format!("{}d/", self.folder);
        let delta_paths: Vec<&String> = listing
            .iter()
            .filter(|path| path.starts_with(&delta_dir) && **path != own)
            .collect();
        let mut deltas: Vec<(String, IndexFile)> = Vec::new();
        for path in &delta_paths {
            let name = path.rsplit('/').next().unwrap_or_default().to_owned();
            let read = self
                .read(path, |part| matches!(part, Part::Delta { .. }))
                .await;
            if let ReadFile::File(file, _) = read {
                if file.writer == name {
                    deltas.push(((*path).clone(), *file));
                }
            }
        }
        let (shards, mut folded, packs) = match previous.as_ref().map(|file| &file.part) {
            Some(Part::Hot {
                shards,
                folded,
                packs,
                ..
            }) => (
                *shards,
                folded
                    .iter()
                    .map(|folded| (folded.writer.clone(), folded.gen))
                    .collect::<BTreeMap<_, _>>(),
                packs.clone(),
            ),
            _ => (0, BTreeMap::new(), Vec::new()),
        };
        let gen_of = |file: &IndexFile| match file.part {
            Part::Delta { gen, .. } => gen,
            _ => 0,
        };
        let unfolded: Vec<usize> = deltas
            .iter()
            .enumerate()
            .filter(|(_, (_, file))| gen_of(file) > folded.get(&file.writer).copied().unwrap_or(0))
            .map(|(index, _)| index)
            .collect();

        if let Some(previous) = &previous {
            self.take_in(std::slice::from_ref(previous)).await?;
        }
        // The packs go in before the deltas, so a delta's newer part of a graph joins the older part a pack holds.
        // Without `hot`, the packs the listing shows are all the folder holds besides the deltas, and the fold rewrites
        // every pack. With `hot`, a pack it does not name holds nothing the named ones lack, and stays.
        let pack_dir = format!("{}p/", self.folder);
        let before: BTreeSet<String> = if previous.is_none() {
            listing
                .iter()
                .filter(|path| path.starts_with(&pack_dir))
                .cloned()
                .collect()
        } else if shards == 0 {
            BTreeSet::new()
        } else {
            unfolded
                .iter()
                .flat_map(|&index| &deltas[index].1.runs)
                .filter(|run| run.group == GRAPH_GROUP)
                .filter_map(|run| bucket_of(&run.author, shards))
                .map(|bucket| pack_path(&self.folder, shards, bucket))
                .collect()
        };
        for path in &before {
            self.take_in_pack(path, &listed).await?;
        }
        let delta_files: Vec<IndexFile> = deltas.iter().map(|(_, file)| file.clone()).collect();
        let applied = self.take_in(&delta_files).await?;
        // What the shared files add, as another writer's new follow, may not be read yet: `hot` would name it with
        // none of its runs. Checked before any file is written, so a stopped fold leaves the folder as it was.
        let snap = self.snapshot()?;
        if !snap.whole {
            return Err(WriterError::NotWhole);
        }
        let mut touched: BTreeSet<String> = unfolded
            .iter()
            .flat_map(|&index| deltas[index].1.runs.iter().map(|run| run.author.clone()))
            .collect();
        // A pack is rewritten for the leaves dropped from it, and for what its authors hold that it lacks.
        touched.extend(snap.dropped.iter().map(|key| key.author.clone()));
        for (key, runs) in &snap.scopes {
            let unknown = unknown_runs(state.base.get(key), snap.epoch_of(&key.homeserver), runs);
            if unknown.iter().any(|run| !run.entries.is_empty()) {
                touched.insert(key.author.clone());
            }
        }

        let whole = if shards == 0 {
            let part = whole_hot();
            Some(self.writer.hot_of(&snap, part, self.now)?)
        } else {
            None
        };
        let whole_bytes = match &whole {
            Some((model, _)) => Some(encode(model)?.len()),
            None => None,
        };
        let next = self
            .writer
            .shards_after(shards, whole_bytes, &packs, hot_bytes);
        let reshard = next != shards;
        let writers = delta_paths.len() + 1;
        let mut directory: BTreeMap<u64, Pack> = if reshard {
            BTreeMap::new()
        } else {
            packs
                .iter()
                .map(|pack| (pack.bucket, pack.clone()))
                .collect()
        };
        // The packs of the layout this fold replaces, taken in first, deleted once `hot` names the new ones.
        let replaced: Vec<String> = if reshard {
            (0..shards)
                .map(|bucket| pack_path(&self.folder, shards, bucket))
                .collect()
        } else {
            Vec::new()
        };
        for path in &replaced {
            if !before.contains(path) {
                self.take_in_pack(path, &listed).await?;
            }
        }
        let snap = self.snapshot()?;
        let mut base: KnownScopes = state
            .base
            .iter()
            .filter(|(key, _)| snap.scopes.contains_key(*key))
            .map(|(key, known)| (key.clone(), known.clone()))
            .collect();
        let mut holds = KnownScopes::new();
        if next > 0 {
            let share = options
                .budget
                .saturating_sub(hot_bytes)
                .saturating_sub(options.delta_max_bytes * writers)
                / next as usize;
            let every = reshard || previous.is_none();
            let buckets: BTreeSet<u64> = if every {
                (0..next).collect()
            } else {
                touched
                    .iter()
                    .filter_map(|author| bucket_of(author, next))
                    .collect()
            };
            for bucket in buckets {
                let (pack, known) = self.fold_pack(next, bucket, share, &listed).await?;
                directory.insert(bucket, pack);
                base.extend(known.clone());
                holds.extend(known);
            }
        }
        let snap = self.snapshot()?;
        let named: BTreeSet<String> = snap.members.keys().cloned().collect();
        let whole_hot = if next == 0 {
            match whole {
                Some(whole) if !reshard && shards == 0 => Some(whole),
                _ => Some(self.writer.hot_of(&snap, whole_hot(), self.now)?),
            }
        } else {
            None
        };
        if let Some((_, Some(known))) = &whole_hot {
            holds.extend(known.clone());
        }

        // A delta is folded only once the files written here hold all of it: each run went in, and a file written
        // holds its range. Its writer then counts it as shared; until then it sends it again.
        for &index in &unfolded {
            let (_, file) = &deltas[index];
            let held = applied.get(index).copied().unwrap_or(false)
                && file.runs.iter().all(|run| {
                    holds
                        .get(&ScopeKey::of(run))
                        .is_some_and(|known| known.holds(run))
                });
            if held {
                folded.insert(file.writer.clone(), gen_of(file));
            }
        }
        // Its own delta came from the index the files are written from.
        if state.gen > 0 {
            let mine = folded.entry(self.writer.writer_id.clone()).or_insert(0);
            *mine = (*mine).max(state.gen);
        }
        let part = Part::Hot {
            shards: next,
            folded: folded
                .iter()
                .map(|(writer, &gen)| Folded {
                    writer: writer.clone(),
                    gen,
                })
                .collect(),
            packs: directory.values().cloned().collect(),
            cut: Vec::new(),
        };
        let (model, known) = match whole_hot {
            Some((mut model, known)) => {
                model.part = part;
                (model, known)
            }
            None => self.writer.hot_of(&snap, part, self.now)?,
        };
        let hot_budget = (next == 0).then(|| {
            options
                .budget
                .saturating_sub(options.delta_max_bytes * writers)
        });
        let (bytes, kept) = match hot_budget {
            Some(budget) => fit_to_budget(model, budget)?,
            None => {
                let bytes = encode(&model)?;
                (bytes, model.runs)
            }
        };
        put(self.files, &hot_path, &bytes, Some(hot_lock)).await?;
        if let Some(known) = known {
            base.extend(kept_of(&known, &kept));
        }
        info!(
            seed = self.seed,
            shards = next,
            bytes = bytes.len(),
            deltas = deltas.len(),
            "Folded"
        );

        // Each deletion removes only what the files written above hold, or what a read can find again.
        for path in &replaced {
            if let Err(error) = self.files.delete(path).await {
                debug!(path, %error, "Deleting a replaced pack failed");
            }
        }
        for (path, delta) in &deltas {
            if self.now.saturating_sub(delta.written_at) <= options.expiry_ms {
                continue;
            }
            if gen_of(delta) <= folded.get(&delta.writer).copied().unwrap_or(0) {
                self.delete_folded(path, delta).await;
            }
        }
        Ok(SavedState {
            gen: state.gen,
            base_gen: state.gen,
            since: None,
            base,
            sent: KnownScopes::new(),
            hot_known: true,
            hot_members: Some(named),
            fold_waits: false,
            written_seq: state.written_seq,
        })
    }

    /// Locks the pack, takes in what it holds, writes back the runs of its authors trimmed to `share`. The pack's
    /// directory row, and per scope of its authors what it holds once trimmed.
    async fn fold_pack(
        &self,
        shards: u64,
        bucket: u64,
        share: usize,
        listed: &BTreeSet<String>,
    ) -> Result<(Pack, KnownScopes), WriterError> {
        let path = pack_path(&self.folder, shards, bucket);
        let lock = self
            .files
            .lock(&path, self.writer.options.lock_timeout)
            .await?;
        let result = self
            .holding(&lock, async {
                match self
                    .read(&path, |part| *part == Part::Pack { shards, bucket })
                    .await
                {
                    ReadFile::Bad | ReadFile::Unsupported | ReadFile::Unanswered => {
                        return Err(WriterError::Refused(path.clone()))
                    }
                    ReadFile::Missing if listed.contains(&path) => {
                        return Err(WriterError::Refused(path.clone()))
                    }
                    ReadFile::Missing => {}
                    ReadFile::File(file, _) => {
                        self.take_in(&[*file]).await?;
                    }
                }
                let snap = self.snapshot()?;
                let users: BTreeSet<&str> = snap
                    .members
                    .keys()
                    .map(String::as_str)
                    .filter(|user| bucket_of(user, shards) == Some(bucket))
                    .collect();
                let in_bucket = |key: &ScopeKey| bucket_of(&key.author, shards) == Some(bucket);
                let model = self.writer.model_of(
                    Part::Pack { shards, bucket },
                    &snap,
                    &users,
                    // The bucket's members' scopes, and the leaves of the authors it holds.
                    snap.runs_of(in_bucket),
                    self.now,
                );
                let written_at = model.written_at;
                let (bytes, kept) = fit_to_budget(model, share)?;
                put(self.files, &path, &bytes, Some(&lock)).await?;
                let pack = Pack {
                    bucket,
                    bytes: bytes.len() as u64,
                    authors: users.len() as u64,
                    written_at,
                };
                Ok((pack, kept_of(&snap.known_of(in_bucket), &kept)))
            })
            .await;
        if let Err(error) = self.files.unlock(&lock).await {
            debug!(path, %error, "Releasing a pack's lock failed; it lapses");
        }
        result
    }

    /// Deletes another writer's delta this fold took in, unless that writer wrote a newer one since: under the
    /// delta's lock, so a write of the writer meanwhile is refused and lands later, never lost to the delete.
    async fn delete_folded(&self, path: &str, read: &IndexFile) {
        let Ok(lock) = self
            .files
            .lock(path, self.writer.options.lock_timeout)
            .await
        else {
            return;
        };
        let current = self
            .read(path, |part| matches!(part, Part::Delta { .. }))
            .await;
        if let ReadFile::File(current, _) = current {
            if current.written_at == read.written_at && current.part == read.part {
                if let Err(error) = self.files.delete_locked(&lock).await {
                    debug!(path, %error, "Deleting a folded delta failed; left for the next fold");
                }
            }
        }
        let _ = self.files.unlock(&lock).await;
    }
}

fn whole_hot() -> Part {
    Part::Hot {
        shards: 0,
        folded: Vec::new(),
        packs: Vec::new(),
        cut: Vec::new(),
    }
}

/// The shards and bucket of a pack's path, `p/<S>/<b>`.
fn pack_of_path(folder: &str, path: &str) -> Option<(u64, u64)> {
    let (shards, bucket) = path
        .strip_prefix(folder)?
        .strip_prefix("p/")?
        .split_once('/')?;
    Some((shards.parse().ok()?, bucket.parse().ok()?))
}

async fn read_file(
    files: &dyn IndexWrites,
    path: &str,
    seed: &str,
    expected: impl Fn(&Part) -> bool,
) -> ReadFile {
    let bytes = match files.read(path).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return ReadFile::Missing,
        Err(_) => return ReadFile::Unanswered,
    };
    let len = bytes.len();
    match decode(&bytes) {
        Ok(file)
            if file.seed == seed
                && expected(&file.part)
                && file.runs.iter().all(|run| is_saved_group(&run.group)) =>
        {
            ReadFile::File(Box::new(file), len)
        }
        Ok(_) => ReadFile::Bad,
        Err(IndexFileError::UnknownVersion(_)) => ReadFile::Unsupported,
        Err(_) => ReadFile::Bad,
    }
}

/// Writes a file only once it decodes again.
async fn put(
    files: &dyn IndexWrites,
    path: &str,
    bytes: &[u8],
    lock: Option<&FileLock>,
) -> Result<(), WriterError> {
    decode(bytes)?;
    match lock {
        Some(lock) => files.write_locked(lock, bytes.to_vec()).await?,
        None => files.write(path, bytes.to_vec()).await?,
    }
    Ok(())
}
