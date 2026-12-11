//! The Nook's reader: it reads the people in its users' circles from their homeservers and folds what they write into
//! every user's index whose circle holds them.
//!
//! Each person is read once, however many users' circles hold them, with the key-based loop the watcher uses
//! (`nexus-hs-reader`): one task per homeserver, up to 50 people per request, quiet people read less often, a failing
//! homeserver backed off. The loop's lookups come from memory, which the users' saved indexes fill:
//!
//! - who a homeserver serves: the people of the circles read there;
//! - where a person resumes: how far the runs of their scopes reach;
//! - whether a person is still read there: the homeserver they are read on.
//!
//! A person seen for the first time is caught up before the loop reads them, as pubky-app's crawler reads them: their
//! follows and profile whole from the start of their stream, their posts and tags newest first back to the window's
//! start. The window starts where the homeserver's [`Clock`] places it, from the dates of the posts read there, the
//! same for everyone on it: a post with an old date written after it is in the window, as pubky-app keeps it. When
//! later reads place the start lower, the people read down to the old start are read on below it.
//!
//! After each round, the bodies of new posts and tags are read where they may point somewhere the user should see soon:
//! from people two hops or more out, at the user (N7b); with [`ReaderOptions::leaves`] on, from the people the user
//! follows, at a post of someone in no circle, which is then read whole with its author's profile into the user's
//! leaves (N7c). Leaves are never read again: a device fetches the post's newer versions when it shows it.

mod clock;
mod runs;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use base64::Engine;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nexus_hs_reader::homeserver::{HomeserverClient, HsError, HsErrorKind, HsOp, HsStreamEvent};
use nexus_hs_reader::key_based::{
    HomeserverUsers, KeyBasedReader, ReadError, ReadsHere, RunOutcome, UserCursors, UserEvents,
};
use nexus_hs_reader::{
    EventType, HomeserverBackoff, QuietBackoff, UserNotFoundBackoff, UserResumePoints,
};
use pubky::{PubkyResource, PublicKey};
use pubky_social_specs::PubkyId;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

pub use clock::{Clock, CLOCK_SKEW_MICROS};
pub use runs::{
    dated_micros, group_of, is_post_version, is_tag, leaf_runs, post_folder, post_id_of,
    post_micros, post_target, run_of, ACTIVITY_GROUP, ACTIVITY_PATHS, GRAPH_PATHS, POSTS_PREFIX,
    PROFILE_PATH, SOCIAL_PATHS,
};

use crate::index::layout::{is_leaf_group, post_leaf, PROFILE_LEAF};
use crate::index::merge::{compact_runs, coverage_of_runs};
use crate::index::{Entry, HomeserverRow, IndexFile, InvalidIndexInput, Mark, Resolved, Run};
use crate::schedule::Urgency;
use crate::store::{IndexStore, ScopeKey, UserIndex, FOLLOWS_PREFIX, GRAPH_GROUP};

/// What a person's public tree is read under, to find their newest event.
const PUBLIC_ROOT: &str = "/pub/";

/// How the reader reads.
#[derive(Debug, Clone)]
pub struct ReaderOptions {
    /// Most events one request brings, across the people it asks for.
    pub limit: u16,
    /// How far back a person's posts and tags are read when they are first seen.
    pub window_days: u64,
    /// How long one run may spend on one homeserver.
    pub budget: Duration,
    /// How long the reader waits between rounds.
    pub interval: Duration,
    /// Most events one person's catch-up may read before it is given up: a homeserver cannot make it read forever.
    pub max_catch_up_events: usize,
    /// Most post versions a person's window holds, as pubky-app caps it: a read stops above the first one past it.
    pub window_max_entries: usize,
    /// Most paths a person's window holds, as pubky-app caps it.
    pub window_max_paths: usize,
    /// Whether outsiders' posts that the circle's posts reply to or embed, and those inbox pings announce, are saved as
    /// pubky-app's leaf scopes. The Nook's config turns it on by default; tests pick.
    pub leaves: bool,
}

impl Default for ReaderOptions {
    fn default() -> Self {
        Self {
            limit: 1000,
            window_days: 30,
            budget: Duration::from_secs(60),
            interval: Duration::from_secs(10),
            max_catch_up_events: 100_000,
            window_max_entries: 1000,
            window_max_paths: 10_000,
            leaves: false,
        }
    }
}

/// One person the reader reads, and how far.
#[derive(Debug, Default)]
struct Person {
    /// The homeserver they are read on, once known.
    homeserver: Option<String>,
    /// When the PKARR record naming `homeserver` was signed (ms), 0 when unknown: a newer record moves them.
    home_signed_at: u64,
    /// The newest lookup of their PKARR record that named `homeserver`, by the reader or a writer whose file it loaded:
    /// what the member rows of the files it writes record, so a device knows where to fetch their files from. `None`
    /// while `homeserver` only comes from where an index holds their graph.
    resolved: Option<Resolved>,
    /// Whether their scopes reach where the loop can read on from: their graph whole, their activity to the window.
    caught_up: bool,
    /// A catch-up of them ended, read or failed: the circle counts as read without them, so someone who cannot be read
    /// (no PKARR record, a homeserver that keeps failing) never holds a fold back.
    tried: bool,
    /// Their graph is read whole up to here.
    graph_head: u64,
    /// Their activity is read down to here, exclusive: older events are outside the window.
    activity_floor: u64,
    /// Their activity is read up to here.
    activity_head: u64,
    /// The reader's own runs of them on `homeserver`, per group, compacted: what a user whose circle gains them gets.
    runs: BTreeMap<String, Vec<Run>>,
    /// While a run reads them: the cursor it read from, and the events handled since.
    from: u64,
    pending: Vec<HsStreamEvent>,
}

impl Person {
    /// Where the loop reads them from: past what both groups hold.
    fn resume(&self) -> u64 {
        self.graph_head.min(self.activity_head)
    }
}

/// The users' indexes and the people read for them.
#[derive(Debug)]
struct State {
    store: IndexStore,
    people: HashMap<String, Person>,
    /// Per homeserver, the dates of the writes read there.
    clocks: HashMap<String, Clock>,
    /// Per homeserver read, the log the reader names it by and the highest event it read there: what its files say
    /// they were read from.
    logs: HashMap<String, HomeserverRow>,
    /// Per user, how soon their folder should have what their index gained since the scheduler last asked.
    changes: HashMap<String, Urgency>,
    /// Per user, how many changes were noted for them: a snapshot carries it, so a write is known to hold a change.
    seqs: HashMap<String, u64>,
    /// Posts and tags read live whose bodies may point at a user, or at an outsider's post a user's leaves should hold.
    to_check: Vec<Check>,
    /// Whether leaves are saved ([`ReaderOptions::leaves`]).
    leaves: bool,
    /// Outsiders' posts the circle's posts point at, to read as leaves after the round's body checks.
    to_leaf: Vec<LeafAsk>,
    /// Per user, per leaf held, when the newest post pointing at it was made (µs): it stays while that is inside the
    /// window. A leaf taken in from a file has no entry here and is dated by its own post.
    leaf_dates: HashMap<String, HashMap<ScopeKey, i64>>,
    /// Per user, the leaves dropped that their files may still hold, until a fold rewrites those files.
    leaf_dropped: HashMap<String, BTreeSet<ScopeKey>>,
}

/// A record whose body is read to tell whether it points at any of `users`, and, for `leaf_users`, at an outsider's
/// post their leaves should hold.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Check {
    person: String,
    homeserver: String,
    path: String,
    users: Vec<String>,
    leaf_users: Vec<String>,
}

/// An outsider's post that a post in `user`'s circle, made at `pointed_at` (µs), replies to or embeds.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LeafAsk {
    author: String,
    post_id: String,
    user: String,
    pointed_at: i64,
}

/// An outsider's post read for the `users` who asked for it, with when each pointed at it: the homeserver it was read
/// on and its events, or why it could not be.
struct LeafRead {
    author: String,
    post_id: String,
    users: Vec<(String, i64)>,
    read: Result<(String, Vec<HsStreamEvent>), ReaderError>,
}

/// How many of a sender's newest post events an inbox ping reads: a newer ping replaces an older one, so the posts the
/// older one announced are found here.
pub const PING_POSTS: u16 = 20;

/// What a ping's read of a sender's post events found of one post, newest event first.
#[derive(Default)]
struct Versions {
    /// Version paths deleted.
    deleted: HashSet<String>,
    /// The newest version written and not deleted since: `None` when every version read was deleted.
    live: Option<String>,
}

/// Most outsiders' posts one round reads as leaves.
const MAX_LEAVES_PER_ROUND: usize = 50;

/// Most bodies one round reads: past it a record waits with the rest of the circle's changes.
const MAX_CHECKS_PER_ROUND: usize = 200;
/// Bodies read at once.
const CHECK_CONCURRENCY: usize = 8;
/// Longest the body checks of one round may take: past it the rest are dropped and the next round starts on time.
const CHECK_BUDGET: Duration = Duration::from_secs(5);

impl State {
    /// Adds `person`'s runs to `user`'s index, and notes the change for the scheduler: soon for the user and the people
    /// they follow, later for the rest of the circle. Runs with no entry only move heads, which no folder needs soon.
    fn add_to(&mut self, user: &str, person: &str, runs: &[Run]) -> Result<(), InvalidIndexInput> {
        self.store.add_runs(user, runs)?;
        if runs.iter().any(|run| !run.entries.is_empty()) {
            let near = self.hop(user, person).is_some_and(|hop| hop <= 1);
            self.note_change(user, if near { Urgency::Soon } else { Urgency::Later });
        }
        Ok(())
    }

    /// How far `person` is in `user`'s circle.
    fn hop(&self, user: &str, person: &str) -> Option<u64> {
        self.store.get(user)?.circle.get(person).copied()
    }

    fn note_change(&mut self, user: &str, urgency: Urgency) {
        *self.seqs.entry(user.to_owned()).or_default() += 1;
        let noted = self.changes.entry(user.to_owned()).or_insert(urgency);
        *noted = (*noted).max(urgency);
    }

    /// Of `person`'s runs read live, what may point at a user they are two hops or more from (nearer, it is soon
    /// anyway): a follow of the user, which its path names, is soon at once; a post or tag is checked after the round.
    /// With leaves on, a post of someone a user follows (or the user's own) is checked too, for an outsider's post it
    /// replies to or embeds.
    fn note_aims(&mut self, person: &str, homeserver: &str, runs: &[Run]) {
        let mut far = Vec::new();
        let mut near = Vec::new();
        for user in self.store.users_of(person) {
            match self.hop(user, person) {
                Some(hop) if hop > 1 => far.push(user.to_owned()),
                Some(_) if self.leaves => near.push(user.to_owned()),
                _ => {}
            }
        }
        if far.is_empty() && near.is_empty() {
            return;
        }
        for path in runs
            .iter()
            .flat_map(|run| &run.entries)
            .filter(|entry| entry.is_record())
            .map(Entry::path)
        {
            if let Some(followed) = path
                .strip_prefix(FOLLOWS_PREFIX)
                .and_then(|file| file.strip_suffix(".json"))
            {
                if far.iter().any(|user| user == followed) {
                    self.note_change(followed, Urgency::Soon);
                }
            } else if (is_post_version(path) && !(far.is_empty() && near.is_empty()))
                || (is_tag(path) && !far.is_empty())
            {
                if self.to_check.len() >= MAX_CHECKS_PER_ROUND {
                    debug!(
                        person,
                        path, "Too many bodies to check this round; left with the circle's changes"
                    );
                    continue;
                }
                self.to_check.push(Check {
                    person: person.to_owned(),
                    homeserver: homeserver.to_owned(),
                    path: path.to_owned(),
                    users: far.clone(),
                    leaf_users: if is_post_version(path) {
                        near.clone()
                    } else {
                        Vec::new()
                    },
                });
            }
        }
    }

    /// Adds to `homeserver`'s clock the writes of `events` their paths date. Only a write dates its cursor: a delete
    /// of an old path can happen any time later.
    fn date<'a>(&mut self, homeserver: &str, events: impl IntoIterator<Item = &'a HsStreamEvent>) {
        let now = now_micros();
        for event in events {
            self.note(homeserver, event);
            if event.event_type != EventType::Put {
                continue;
            }
            if let Some(at) = dated_micros(event.path()) {
                self.clocks
                    .entry(homeserver.to_owned())
                    .or_default()
                    .add(event.cursor, at, now);
            }
        }
    }

    /// Notes an event read on `homeserver`: the first read names its log, and the highest event read is its mark.
    fn note(&mut self, homeserver: &str, event: &HsStreamEvent) {
        let row = self
            .logs
            .entry(homeserver.to_owned())
            .or_insert_with(|| HomeserverRow {
                homeserver: homeserver.to_owned(),
                epoch: contact_epoch(now_micros() / 1000),
                mark: None,
            });
        if row
            .mark
            .as_ref()
            .is_none_or(|mark| event.cursor > mark.cursor.0)
        {
            row.mark = Some(mark_of(event));
        }
    }

    /// The cursor `homeserver`'s clock places at `start` (µs), `None` while it may lie below all it knows.
    fn cutoff(&self, homeserver: &str, start: i64) -> Option<u64> {
        self.clocks.get(homeserver)?.cutoff(start)
    }

    /// Adds `runs` of `person` to the reader's own and to every index whose circle holds them, then works out again
    /// the circles of those users when the runs touched follows.
    fn fold(&mut self, person: &str, runs: Vec<Run>) {
        if runs.is_empty() {
            return;
        }
        if let Some(known) = self.people.get_mut(person) {
            for run in &runs {
                let held = known.runs.entry(run.group.clone()).or_default();
                held.push(run.clone());
                match compact_runs(held) {
                    Ok(compacted) => *held = compacted,
                    Err(error) => {
                        warn!(person, %error, "Runs of a person contradict what the reader holds; reading them again");
                        known.caught_up = false;
                    }
                }
            }
        }
        let users: Vec<String> = self.store.users_of(person).map(str::to_owned).collect();
        for user in &users {
            if let Err(error) = self.add_to(user, person, &runs) {
                warn!(user, person, %error, "Runs contradict a user's index; left out of it");
            }
        }
        let follows_changed = runs
            .iter()
            .any(|run| run.group == GRAPH_GROUP && !run.entries.is_empty());
        if follows_changed {
            self.grow(users);
        }
    }

    /// Works out again the circles of `users` until none gains anyone. A person a circle gains brings what the reader
    /// holds of them (or what the indexes hold, adopted), and their follows can bring more, so a user whose index
    /// gained runs is worked out again too.
    fn grow(&mut self, users: Vec<String>) {
        let mut work = users;
        while let Some(user) = work.pop() {
            for person in self.store.recircle(&user) {
                self.place_from_indexes(&person);
                let caught_up = self
                    .people
                    .get(&person)
                    .is_some_and(|known| known.caught_up);
                if caught_up {
                    if self.attach(&user, &person) {
                        work.push(user.clone());
                    }
                } else {
                    work.extend(adopt(self, &person));
                }
            }
        }
    }

    /// Gives `user`'s index what the reader holds of `person`, who joined their circle. Returns whether it added any
    /// runs; a person not read yet adds none until caught up.
    fn attach(&mut self, user: &str, person: &str) -> bool {
        let known = self.people.entry(person.to_owned()).or_default();
        if !known.caught_up {
            return false;
        }
        let runs: Vec<Run> = known.runs.values().flatten().cloned().collect();
        if runs.is_empty() {
            return false;
        }
        match self.add_to(user, person, &runs) {
            Ok(()) => true,
            Err(error) => {
                warn!(user, person, %error, "Runs contradict a user's index; left out of it");
                false
            }
        }
    }

    /// Reads `person` on `home`, a homeserver and when the PKARR record naming it was signed (ms, 0 when unknown), when
    /// they have no homeserver yet or the record is newer than the one they are read on. A move starts their reading
    /// over on the new homeserver; what the indexes hold of the old one stays there.
    fn place(&mut self, person: &str, home: Option<(String, u64)>) {
        let known = self.people.entry(person.to_owned()).or_default();
        let Some((homeserver, signed_at)) = home else {
            return;
        };
        match known.homeserver.as_deref() {
            None => {
                known.homeserver = Some(homeserver);
                known.home_signed_at = signed_at;
            }
            Some(current) if current == homeserver => {
                known.home_signed_at = known.home_signed_at.max(signed_at);
            }
            Some(current) if signed_at > known.home_signed_at => {
                info!(
                    person,
                    from = current,
                    to = homeserver,
                    "Person moved; reading them on their new homeserver"
                );
                *known = Person {
                    homeserver: Some(homeserver),
                    home_signed_at: signed_at,
                    ..Person::default()
                };
            }
            Some(_) => {}
        }
    }

    /// Records a lookup of `person`'s PKARR record that named `resolved.homeserver`, once `place` reads them there: the
    /// newest one stays, and one naming another homeserver than they are read on is not theirs any more.
    fn note_resolved(&mut self, person: &str, resolved: Resolved) {
        let Some(known) = self.people.get_mut(person) else {
            return;
        };
        if known.homeserver.as_deref() != Some(resolved.homeserver.as_str()) {
            return;
        }
        let newer = known.resolved.as_ref().is_none_or(|current| {
            (resolved.signed_at, resolved.resolved_at) > (current.signed_at, current.resolved_at)
        });
        if newer {
            known.resolved = Some(resolved);
        }
    }

    /// Places `person` where the indexes hold them (`home_of`), with the newest lookup an index recorded of them: a user
    /// whose own files never named their homeserver still writes it once another user's did.
    fn place_from_indexes(&mut self, person: &str) {
        let home = home_of(&self.store, person);
        self.place(person, home);
        if let Some(resolved) = resolved_of(&self.store, person) {
            self.note_resolved(person, resolved);
        }
    }

    /// Forgets everything read on `homeserver`, whose log no longer holds an event a mark names: every index's runs
    /// there, and the reader's own reading of the people on it, who are caught up again from the start.
    fn forget_homeserver(&mut self, homeserver: &str) {
        self.store.drop_homeserver(homeserver);
        // The dates it knows may be of events the restored log no longer holds.
        self.clocks.remove(homeserver);
        // A restored log is another log: what is read there from now on is named anew.
        if let Some(row) = self.logs.get_mut(homeserver) {
            row.epoch = restore_epoch(&row.epoch, now_micros() / 1000);
            row.mark = None;
        }
        for known in self.people.values_mut() {
            if known.homeserver.as_deref() == Some(homeserver) {
                let home_signed_at = known.home_signed_at;
                let resolved = known.resolved.take();
                *known = Person {
                    homeserver: Some(homeserver.to_owned()),
                    home_signed_at,
                    resolved,
                    ..Person::default()
                };
            }
        }
        // Dropping a homeserver can bring a person's graph on another one into use, and its follows into circles.
        // After the reset above, so what the reader held from the dropped homeserver is not attached again.
        let seeds: Vec<String> = self.store.seeds().map(str::to_owned).collect();
        self.grow(seeds);
    }
}

/// What a homeserver said of a mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkCheck {
    /// It holds the marked event: the runs read there stand.
    Holds,
    /// It answered without the marked event: it was restored, and what was read there may be gone.
    Refuted,
    /// The read failed: nothing is known, the runs stay and the mark is checked again.
    Unknown,
}

/// What a failed mark read says: a 404 is the homeserver answering that it holds no such user, any other failure
/// says nothing.
fn mark_check_of(error: &HsError) -> MarkCheck {
    if matches!(error.kind, HsErrorKind::NotFound(_)) {
        MarkCheck::Refuted
    } else {
        MarkCheck::Unknown
    }
}

/// What a catch-up read of one person.
struct CaughtUp {
    runs: Vec<Run>,
    graph_head: u64,
    activity_floor: u64,
    activity_head: u64,
}

/// What a person's window holds above where a read of it starts: paths, and post versions dated inside the window.
#[derive(Debug, Default, Clone, Copy)]
struct Held {
    paths: usize,
    rendered: usize,
}

/// A newest-first read of a person's window: the events it kept and where it stopped, exclusive.
struct Window {
    events: Vec<HsStreamEvent>,
    tail: u64,
}

/// Whether a path counts as a post version shown in the window: one its date does not put before `start`.
fn renders_in(path: &str, start: i64) -> bool {
    is_post_version(path) && dated_micros(path).is_none_or(|at| at >= start)
}

/// What `known`'s window holds, for a read below it.
fn held_of(known: &Person, start: i64) -> Held {
    let mut paths = HashSet::new();
    let mut rendered = 0;
    for entry in known
        .runs
        .get(ACTIVITY_GROUP)
        .into_iter()
        .flatten()
        .flat_map(|run| &run.entries)
    {
        if paths.insert(entry.path()) && renders_in(entry.path(), start) {
            rendered += 1;
        }
    }
    Held {
        paths: paths.len(),
        rendered,
    }
}

/// Checks that a page of a catch-up moves on from `from` in its direction, so a homeserver repeating a page cannot
/// keep the catch-up reading.
fn check_page(
    hs: &str,
    person: &str,
    from: Option<u64>,
    page: &[HsStreamEvent],
    reverse: bool,
) -> Result<(), ReaderError> {
    let mut previous = from;
    for event in page {
        let moves_on = previous.is_none_or(|previous| {
            if reverse {
                event.cursor < previous
            } else {
                event.cursor > previous
            }
        });
        if !moves_on {
            return Err(ReaderError::cursor_out_of_order(
                hs,
                person,
                event.cursor,
                previous.unwrap_or_default(),
            ));
        }
        previous = Some(event.cursor);
    }
    Ok(())
}

/// Reads the people in the circles of the Nook's users.
pub struct NookReader {
    client: Arc<dyn HomeserverClient>,
    options: ReaderOptions,
    state: Arc<Mutex<State>>,
    hs_backoff: Arc<HomeserverBackoff>,
    quiet: Arc<QuietBackoff>,
    not_found: Arc<UserNotFoundBackoff>,
    resume_points: Arc<UserResumePoints>,
    /// Marks whose check failed, by homeserver: checked again each round until the homeserver answers.
    pending_marks: Mutex<Vec<(String, Mark)>>,
}

impl NookReader {
    pub fn new(client: Arc<dyn HomeserverClient>, options: ReaderOptions, hops: u64) -> Self {
        let leaves = options.leaves;
        Self {
            client,
            options,
            state: Arc::new(Mutex::new(State {
                store: IndexStore::new(hops),
                people: HashMap::new(),
                clocks: HashMap::new(),
                logs: HashMap::new(),
                changes: HashMap::new(),
                seqs: HashMap::new(),
                to_check: Vec::new(),
                leaves,
                to_leaf: Vec::new(),
                leaf_dates: HashMap::new(),
                leaf_dropped: HashMap::new(),
            })),
            hs_backoff: Arc::new(HomeserverBackoff::default()),
            quiet: Arc::new(QuietBackoff::default()),
            not_found: Arc::new(UserNotFoundBackoff::default()),
            resume_points: Arc::new(UserResumePoints::default()),
            pending_marks: Mutex::new(Vec::new()),
        }
    }

    /// Backs off failing homeservers with `backoff` instead of the default (a minute, doubling up to an hour).
    pub fn with_homeserver_backoff(mut self, backoff: HomeserverBackoff) -> Self {
        self.hs_backoff = Arc::new(backoff);
        self
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Reads with `f` the index held for `seed`.
    pub fn with_index<T>(&self, seed: &str, f: impl FnOnce(Option<&UserIndex>) -> T) -> T {
        let state = self.state();
        f(state.store.get(seed).map(|loaded| &loaded.index))
    }

    /// Reads with `f` the users' indexes and circles.
    pub fn with_store<T>(&self, f: impl FnOnce(&IndexStore) -> T) -> T {
        f(&self.state().store)
    }

    /// Takes `index`, a user's loaded saved index, after checking its marks. A homeserver that answers without its
    /// mark's event was restored: what every index holds of it is dropped and read again. A check that fails keeps the
    /// runs and is tried again each round. Its circle's people are read from the next round; the user themselves every
    /// round, never backed off as quiet, so their own writes show at once.
    pub async fn add_user(&self, mut index: UserIndex) {
        if let Ok(seed) = index.seed.parse::<PublicKey>() {
            self.quiet.exempt(&seed).await;
        }
        let rows: Vec<(String, Mark)> = index
            .homeservers
            .values()
            .filter_map(|row| row.mark.clone().map(|mark| (row.homeserver.clone(), mark)))
            .collect();
        let mut refuted = Vec::new();
        for (homeserver, mark) in rows {
            match self.check_mark(&homeserver, &mark).await {
                MarkCheck::Holds => {}
                MarkCheck::Refuted => {
                    info!(
                        seed = index.seed,
                        homeserver,
                        cursor = mark.cursor.0,
                        "Mark refuted; reading again"
                    );
                    index.drop_homeserver(&homeserver);
                    refuted.push(homeserver);
                }
                MarkCheck::Unknown => {
                    info!(
                        seed = index.seed,
                        homeserver,
                        cursor = mark.cursor.0,
                        "Mark not checked; trying again"
                    );
                    self.pending_marks().push((homeserver, mark));
                }
            }
        }

        let mut state = self.state();
        for homeserver in &refuted {
            state.forget_homeserver(homeserver);
        }
        let seed = index.seed.clone();
        state.store.insert(index);
        let circle: Vec<String> = state
            .store
            .get(&seed)
            .map(|loaded| loaded.circle.keys().cloned().collect())
            .unwrap_or_default();
        let mut touched = vec![seed.clone()];
        for person in circle {
            state.place_from_indexes(&person);
            let caught_up = state
                .people
                .get(&person)
                .is_some_and(|known| known.caught_up);
            if caught_up {
                state.attach(&seed, &person);
            } else {
                touched.extend(adopt(&mut state, &person));
            }
        }
        state.grow(touched);
    }

    /// Stops indexing `seed`: their index and circle are dropped, and anyone in no other user's circle is no longer
    /// read. Returns whether they were indexed.
    pub async fn remove_user(&self, seed: &str) -> bool {
        if let Ok(key) = seed.parse::<PublicKey>() {
            self.quiet.unexempt(&key).await;
        }
        let mut state = self.state();
        if state.store.remove(seed).is_none() {
            return false;
        }
        state.changes.remove(seed);
        state.to_check.retain_mut(|check| {
            check.users.retain(|user| user != seed);
            check.leaf_users.retain(|user| user != seed);
            !(check.users.is_empty() && check.leaf_users.is_empty())
        });
        state.to_leaf.retain(|ask| ask.user != seed);
        state.leaf_dates.remove(seed);
        state.seqs.remove(seed);
        state.leaf_dropped.remove(seed);
        let State { store, people, .. } = &mut *state;
        people.retain(|person, _| store.users_of(person).next().is_some());
        true
    }

    /// The users whose index gained entries since the last call, with how soon their folder should have them.
    pub fn take_changes(&self) -> HashMap<String, Urgency> {
        std::mem::take(&mut self.state().changes)
    }

    /// Whether the reader cannot read `seed`: it has no homeserver for them, has not caught them up (a catch-up that
    /// failed or ran out of time leaves them so until one succeeds), or backs off from their homeserver.
    pub fn reading_fails(&self, seed: &str) -> bool {
        let homeserver = {
            let state = self.state();
            match state.people.get(seed) {
                Some(known) if known.caught_up => known.homeserver.clone(),
                _ => None,
            }
        };
        homeserver.is_none_or(|homeserver| self.hs_backoff.should_skip(&homeserver))
    }

    /// Reads the bodies of the records noted this round, and makes a user's change soon when one points at them: a
    /// reply to, repost of or tag on something of theirs. At most [`CHECK_BUDGET`], and no further once `shutdown`
    /// turns true: a body not read in time, or that fails to read, leaves the change as it was.
    async fn check_aims(&self, shutdown: &watch::Receiver<bool>) {
        let mut shutdown = shutdown.clone();
        tokio::select! {
            () = self.read_aims() => {}
            () = tokio::time::sleep(CHECK_BUDGET) => debug!("Body checks ran out of time; the rest wait with the circle's changes"),
            _ = shutdown.wait_for(|stop| *stop) => {}
        }
    }

    /// Dropped part-way, its tasks are aborted with the `JoinSet`.
    async fn read_aims(&self) {
        let checks = std::mem::take(&mut self.state().to_check);
        let mut tasks = JoinSet::new();
        for check in checks {
            if self.hs_backoff.should_skip(&check.homeserver) {
                continue;
            }
            let (Ok(homeserver), Ok(person)) = (
                PubkyId::try_from(check.homeserver.as_str()),
                check.person.parse::<PublicKey>(),
            ) else {
                continue;
            };
            let Ok(resource) = PubkyResource::new(person, &check.path) else {
                continue;
            };
            while tasks.len() >= CHECK_CONCURRENCY {
                if let Some(Ok(done)) = tasks.join_next().await {
                    self.aimed(done);
                }
            }
            let client = self.client.clone();
            tasks.spawn(async move {
                let body = client.get_resource(&homeserver, &resource).await;
                (check, body)
            });
        }
        while let Some(joined) = tasks.join_next().await {
            if let Ok(done) = joined {
                self.aimed(done);
            }
        }
    }

    fn aimed(&self, (check, body): (Check, Result<Vec<u8>, HsError>)) {
        let body = match body {
            Ok(body) => body,
            Err(error) => {
                debug!(person = check.person, path = check.path, %error, "Reading a body failed");
                return;
            }
        };
        let targets = targets_of(&body);
        let mut state = self.state();
        for user in check.users.iter().filter(|user| targets.contains(user)) {
            debug!(
                user,
                person = check.person,
                path = check.path,
                "A record points at the user"
            );
            state.note_change(user, Urgency::Soon);
        }
        if check.leaf_users.is_empty() {
            return;
        }
        let pointed_at = dated_micros(&check.path).unwrap_or_else(now_micros);
        for (author, post_id) in posts_of(&body) {
            for user in &check.leaf_users {
                // A post of the circle is read with it; the user's own is theirs.
                if author == *user || state.hop(user, &author).is_some() {
                    continue;
                }
                if state.to_leaf.len() >= MAX_LEAVES_PER_ROUND {
                    debug!(
                        user,
                        author, post_id, "Too many leaves this round; left out"
                    );
                    return;
                }
                state.to_leaf.push(LeafAsk {
                    author: author.clone(),
                    post_id: post_id.clone(),
                    user: user.clone(),
                    pointed_at,
                });
            }
        }
    }

    /// Whether a leaf of `group` read from a file may be kept, by what a file tells: leaves are on, and a post leaf's own
    /// post is inside the window starting at `start` (a profile follows its posts when pruned).
    fn keeps_leaf(&self, group: &str, start: i64) -> bool {
        self.options.leaves
            && group
                .strip_prefix("post:")
                .is_none_or(|id| post_micros(id).is_some_and(|date| date >= start))
    }

    /// Reads the outsiders' posts this round's body checks found, each with its author's profile, into the leaves of
    /// the users whose circle pointed at them. At most [`CHECK_BUDGET`], and no further once `shutdown` turns true: a
    /// post not read in time is read when the circle points at it again.
    async fn read_leaves(&self, shutdown: &watch::Receiver<bool>) {
        let asks = std::mem::take(&mut self.state().to_leaf);
        if asks.is_empty() {
            return;
        }
        let mut shutdown = shutdown.clone();
        tokio::select! {
            () = self.read_leaves_of(asks) => {}
            () = tokio::time::sleep(CHECK_BUDGET) => debug!("Leaf reads ran out of time; the rest wait for the next pointer"),
            _ = shutdown.wait_for(|stop| *stop) => {}
        }
    }

    /// Dropped part-way, its tasks are aborted with the `JoinSet`.
    async fn read_leaves_of(&self, asks: Vec<LeafAsk>) {
        // Per post, who asked for it and when they pointed at it.
        let mut posts: BTreeMap<(String, String), Vec<(String, i64)>> = BTreeMap::new();
        for ask in asks {
            posts
                .entry((ask.author, ask.post_id))
                .or_default()
                .push((ask.user, ask.pointed_at));
        }
        let mut tasks = JoinSet::new();
        for ((author, post_id), users) in posts {
            // A user holding the leaf already only moves its date: a leaf is read once.
            let users = self.date_held(&author, &post_id, users);
            if users.is_empty() {
                continue;
            }
            while tasks.len() >= CHECK_CONCURRENCY {
                if let Some(Ok(done)) = tasks.join_next().await {
                    self.leaf_read(done);
                }
            }
            let home = self
                .state()
                .people
                .get(&author)
                .and_then(|person| person.homeserver.clone());
            let (client, limit) = (self.client.clone(), self.options.limit);
            tasks.spawn(async move {
                let read = read_leaf(client.as_ref(), &author, &post_id, home, limit).await;
                LeafRead {
                    author,
                    post_id,
                    users,
                    read,
                }
            });
        }
        while let Some(joined) = tasks.join_next().await {
            if let Ok(done) = joined {
                self.leaf_read(done);
            }
        }
    }

    /// How many changes were noted for `user`: once the scheduler's [`SavedState::written_seq`] reaches it, their folder
    /// holds everything read for them so far.
    ///
    /// [`SavedState::written_seq`]: crate::writer::SavedState::written_seq
    pub fn change_seq(&self, user: &str) -> u64 {
        self.state().seqs.get(user).copied().unwrap_or(0)
    }

    /// Asks for `user`'s folder to be written soon, as a change near them would.
    pub fn flush_soon(&self, user: &str) {
        self.state().note_change(user, Urgency::Soon);
    }

    /// Handles an inbox ping `sender` sent `user` (N9): reads the sender's [`PING_POSTS`] newest post events and the post
    /// `hint` names, and saves those that reply to, embed or mention the user as leaves (each with the sender's
    /// profile), noted soon for the scheduler. How many new posts were found is returned; 0 for a sender in the user's
    /// circle, whom the circle reads anyway, or when every post is saved already. Any read that fails (the sender's
    /// events, a body, a post or profile to save) is an error, which leaves the ping to try again.
    pub async fn take_ping(
        &self,
        user: &str,
        sender: &str,
        hint: Option<&str>,
    ) -> Result<usize, ReaderError> {
        {
            let state = self.state();
            if !self.options.leaves
                || sender == user
                || state.store.get(user).is_none()
                || state.hop(user, sender).is_some()
            {
                return Ok(0);
            }
        }
        let key: PublicKey = sender
            .parse()
            .map_err(|_| ReaderError::Person(format!("{sender} is not a public key")))?;
        let known = self
            .state()
            .people
            .get(sender)
            .and_then(|person| person.homeserver.clone());
        let homeserver = match known {
            Some(homeserver) => homeserver,
            None => self
                .client
                .resolve_own_record(&key)
                .await
                .map_err(|error| ReaderError::Person(format!("resolving {sender}: {error}")))?
                .homeserver()
                .ok_or_else(|| ReaderError::Person(format!("{sender} publishes no homeserver")))?
                .to_string(),
        };
        let hs = PubkyId::try_from(homeserver.as_str())
            .map_err(|_| ReaderError::Person(format!("{homeserver} is not a homeserver key")))?;
        // Per post, newest event first: the version paths deleted, and the newest version written and not deleted
        // after. A post is a folder of versions: deleting an old one after an edit leaves the post.
        let mut versions: BTreeMap<String, Versions> = BTreeMap::new();
        let newest = |events: Vec<HsStreamEvent>, versions: &mut BTreeMap<String, Versions>| {
            for event in events {
                let Some(id) = post_id_of(event.path()) else {
                    continue;
                };
                let post = versions.entry(id.to_owned()).or_default();
                if event.event_type != EventType::Put {
                    post.deleted.insert(event.path().to_owned());
                } else if post.live.is_none() && !post.deleted.contains(event.path()) {
                    post.live = Some(event.path().to_owned());
                }
            }
        };
        let read = self
            .client
            .events_under(
                &hs,
                &[(key.clone(), None)],
                &[POSTS_PREFIX],
                PING_POSTS,
                true,
            )
            .await?;
        if let Some((_, page)) = read.users.into_iter().next() {
            newest(page?, &mut versions);
        }
        let hinted = hint.and_then(post_target).filter(|(author, id)| {
            author == sender && versions.get(id).is_none_or(|post| post.live.is_none())
        });
        if let Some((_, id)) = hinted {
            let folder = post_folder(&id);
            let read = self
                .client
                .events_under(
                    &hs,
                    &[(key.clone(), None)],
                    &[folder.as_str()],
                    PING_POSTS,
                    true,
                )
                .await?;
            if let Some((_, page)) = read.users.into_iter().next() {
                newest(page?, &mut versions);
            }
        }
        let mut asks = Vec::new();
        for (post_id, post) in versions {
            let Some(path) = post.live else {
                continue;
            };
            let Ok(resource) = PubkyResource::new(key.clone(), &path) else {
                continue;
            };
            let body = self.client.get_resource(&hs, &resource).await?;
            if !(targets_of(&body).iter().any(|target| target == user) || mentions(&body, user)) {
                continue;
            }
            let pointed_at = dated_micros(&path).unwrap_or_else(now_micros);
            // A post saved already only moves its date: a sender pinging again saves nothing twice.
            if self
                .date_held(sender, &post_id, vec![(user.to_owned(), pointed_at)])
                .is_empty()
            {
                continue;
            }
            asks.push(LeafAsk {
                author: sender.to_owned(),
                post_id,
                user: user.to_owned(),
                pointed_at,
            });
        }
        let found = asks.len();
        if found > 0 {
            let wanted: Vec<String> = asks.iter().map(|ask| ask.post_id.clone()).collect();
            self.read_leaves_of(asks).await;
            // A leaf read that failed saved nothing: the ping waits for the next try. One whose sender joined the
            // circle meanwhile is read with it.
            let state = self.state();
            let missing = wanted.iter().filter(|post_id| {
                state.hop(user, sender).is_none()
                    && state.store.get(user).is_some_and(|loaded| {
                        loaded
                            .index
                            .scopes_of(sender, &post_leaf(post_id))
                            .next()
                            .is_none()
                    })
            });
            if let Some(post_id) = missing.into_iter().next() {
                return Err(ReaderError::Person(format!(
                    "{sender}'s post {post_id} could not be saved"
                )));
            }
        }
        debug!(user, sender, found, "Inbox ping handled");
        Ok(found)
    }

    /// Of `users`, those whose index lacks the leaf of `author`'s post `post_id`; for the rest its date moves on.
    fn date_held(
        &self,
        author: &str,
        post_id: &str,
        users: Vec<(String, i64)>,
    ) -> Vec<(String, i64)> {
        let group = post_leaf(post_id);
        let mut state = self.state();
        let State {
            store, leaf_dates, ..
        } = &mut *state;
        users
            .into_iter()
            .filter(|(user, pointed_at)| {
                let Some(loaded) = store.get(user) else {
                    return false;
                };
                let held: Vec<ScopeKey> = loaded.index.scopes_of(author, &group).cloned().collect();
                if held.is_empty() {
                    return true;
                }
                let dates = leaf_dates.entry(user.clone()).or_default();
                for key in held {
                    let date = dates.entry(key).or_insert(*pointed_at);
                    *date = (*date).max(*pointed_at);
                }
                false
            })
            .collect()
    }

    fn leaf_read(
        &self,
        LeafRead {
            author,
            post_id,
            users,
            read,
        }: LeafRead,
    ) {
        let (homeserver, events) = match read {
            Ok(read) => read,
            Err(error) => {
                debug!(author, post_id, %error, "Reading an outsider's post failed");
                return;
            }
        };
        let mut state = self.state();
        state.date(&homeserver, &events);
        let head = events.iter().map(|event| event.cursor).max().unwrap_or(0);
        let runs = leaf_runs(&author, &homeserver, &post_id, head, &events);
        if !runs.iter().any(|run| run.group == post_leaf(&post_id)) {
            debug!(author, post_id, "The outsider's post is gone; no leaf");
            return;
        }
        for (user, pointed_at) in users {
            // Gone from the Nook, or the author joined their circle meanwhile.
            if state.store.get(&user).is_none() || state.hop(&user, &author).is_some() {
                continue;
            }
            if let Err(error) = state.store.add_runs(&user, &runs) {
                warn!(user, author, post_id, %error, "A leaf contradicts the index; left out");
                continue;
            }
            let dates = state.leaf_dates.entry(user.clone()).or_default();
            for run in &runs {
                let date = dates.entry(ScopeKey::of(run)).or_insert(pointed_at);
                *date = (*date).max(pointed_at);
            }
            debug!(user, author, post_id, "An outsider's post saved as a leaf");
            state.note_change(&user, Urgency::Soon);
        }
    }

    fn pending_marks(&self) -> MutexGuard<'_, Vec<(String, Mark)>> {
        self.pending_marks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Checks again the marks whose check failed, on homeservers not backing off.
    async fn recheck_marks(&self) {
        let pending = std::mem::take(&mut *self.pending_marks());
        let mut keep = Vec::new();
        for (homeserver, mark) in pending {
            if self.hs_backoff.should_skip(&homeserver) {
                keep.push((homeserver, mark));
                continue;
            }
            match self.check_mark(&homeserver, &mark).await {
                MarkCheck::Holds => {}
                MarkCheck::Refuted => {
                    info!(
                        homeserver,
                        cursor = mark.cursor.0,
                        "Mark refuted; reading again"
                    );
                    self.state().forget_homeserver(&homeserver);
                }
                MarkCheck::Unknown => keep.push((homeserver, mark)),
            }
        }
        self.pending_marks().extend(keep);
    }

    /// Whether `homeserver`'s log still holds the event of `mark`: if not, it was restored, and what a file read of it
    /// before may be gone.
    async fn check_mark(&self, homeserver: &str, mark: &Mark) -> MarkCheck {
        let (Ok(hs), Ok(author)) = (
            PubkyId::try_from(homeserver),
            mark.author.parse::<PublicKey>(),
        ) else {
            return MarkCheck::Refuted;
        };
        let asked = [(author, Some(mark.cursor.0.saturating_sub(1)))];
        let read = match self
            .client
            .events_under(&hs, &asked, &[mark.path.as_str()], 1, false)
            .await
        {
            Ok(read) => read,
            Err(error) => return mark_check_of(&error),
        };
        let events = match read.users.into_iter().next() {
            Some((_, Ok(events))) => events,
            Some((_, Err(error))) => return mark_check_of(&error),
            None => return MarkCheck::Unknown,
        };
        let Some(event) = events.first() else {
            return MarkCheck::Refuted;
        };
        let same_type = matches!(
            (&event.event_type, mark.event_type),
            (EventType::Put, crate::index::EventType::Put)
                | (EventType::Del, crate::index::EventType::Del)
        );
        let same_hash = match (runs::entry_of(event), &mark.hash) {
            (
                crate::index::Entry::Record {
                    hash: Some(read), ..
                },
                Some(marked),
            ) => crate::index::short_hash(&read) == crate::index::short_hash(marked),
            _ => true,
        };
        let holds =
            event.cursor == mark.cursor.0 && event.path() == mark.path && same_type && same_hash;
        if holds {
            MarkCheck::Holds
        } else {
            MarkCheck::Refuted
        }
    }

    /// One round: catches up the people not read yet, then reads every homeserver once, each on its own task.
    /// Returns how each homeserver's run ended.
    pub async fn round(
        &self,
        shutdown: &watch::Receiver<bool>,
    ) -> BTreeMap<String, Result<RunOutcome, ReaderError>> {
        self.recheck_marks().await;
        {
            let start = self.window_start();
            let mut state = self.state();
            for clock in state.clocks.values_mut() {
                clock.prune(start);
            }
            prune_leaves(&mut state, start);
        }
        // One try per person a round: a person whose catch-up failed waits for the next round.
        let mut tried = HashSet::new();
        self.catch_up_all(&mut tried).await;

        let homeservers: Vec<String> = {
            let state = self.state();
            let mut homeservers: Vec<String> = state
                .people
                .values()
                .filter(|person| person.caught_up)
                .filter_map(|person| person.homeserver.clone())
                .collect();
            homeservers.sort();
            homeservers.dedup();
            homeservers
        };

        let mut tasks = JoinSet::new();
        let mut outcomes = BTreeMap::new();
        for homeserver in homeservers {
            if self.hs_backoff.should_skip(&homeserver) {
                debug!(homeserver, "Homeserver backing off; skipped this round");
                continue;
            }
            let Ok(homeserver_id) = PubkyId::try_from(homeserver.as_str()) else {
                continue;
            };
            let lookups = Arc::new(Lookups {
                state: self.state.clone(),
            });
            let reader = KeyBasedReader {
                homeserver_id,
                limit: self.options.limit,
                client: self.client.clone(),
                users: lookups.clone(),
                cursors: lookups.clone(),
                reads_here: lookups.clone(),
                events: lookups,
                user_not_found_backoff: self.not_found.clone(),
                user_resume_points: self.resume_points.clone(),
                shutdown_rx: shutdown.clone(),
                budget: self.options.budget,
                grouped: true,
                quiet: Some(self.quiet.clone()),
                paths: Some(&SOCIAL_PATHS),
            };
            tasks.spawn(async move { (homeserver, reader.run().await) });
        }
        while let Some(joined) = tasks.join_next().await {
            let Ok((homeserver, outcome)) = joined else {
                continue;
            };
            match &outcome {
                Err(error) if error.should_not_retry_now() => {
                    warn!(homeserver, ?error, "Homeserver run failed; backing off");
                    self.hs_backoff.record_failure(&homeserver);
                }
                _ => self.hs_backoff.record_success(&homeserver),
            }
            outcomes.insert(homeserver, outcome);
        }
        self.check_aims(shutdown).await;
        self.read_leaves(shutdown).await;
        // People the circles gained while reading are caught up now, so the next round reads them.
        self.catch_up_all(&mut tried).await;
        outcomes
    }

    /// Reads round after round until `shutdown` turns true.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) {
        while !*shutdown.borrow() {
            self.round(&shutdown).await;
            tokio::select! {
                _ = tokio::time::sleep(self.options.interval) => {}
                _ = shutdown.changed() => {}
            }
        }
    }

    /// Catches up every person not read yet, until no circle gains anyone new.
    async fn catch_up_all(&self, tried: &mut HashSet<String>) {
        loop {
            let waiting: Vec<String> = {
                let state = self.state();
                state
                    .people
                    .iter()
                    .filter(|(person, known)| !known.caught_up && !tried.contains(*person))
                    .filter(|(person, _)| state.store.users_of(person).next().is_some())
                    .map(|(person, _)| person.clone())
                    .collect()
            };
            if waiting.is_empty() {
                self.settle_windows().await;
                return;
            }
            for person in waiting {
                tried.insert(person.clone());
                if let Err(error) = self.catch_up(&person).await {
                    warn!(
                        person,
                        ?error,
                        "Catching a person up failed; trying again next round"
                    );
                }
                if let Some(known) = self.state().people.get_mut(&person) {
                    known.tried = true;
                }
            }
        }
    }

    /// Looks `person` up in PKARR and places them by it, recording the lookup for the files written. Returns the
    /// homeserver they are read on after it: the one the record names, unless an index named a newer one.
    async fn look_up(&self, person: &str, user: &PublicKey) -> Result<String, ReaderError> {
        let record = self
            .client
            .resolve_own_record(user)
            .await
            .map_err(|error| ReaderError::Person(format!("resolving {person}: {error}")))?;
        let Some(homeserver) = record.homeserver() else {
            return Err(ReaderError::Person(format!(
                "{person} publishes no homeserver"
            )));
        };
        let signed_at = record.stored().map_or(0, |stored| {
            u64::try_from(stored.timestamp / 1000).unwrap_or(0)
        });
        let homeserver = homeserver.to_string();
        let mut state = self.state();
        state.place(person, Some((homeserver.clone(), signed_at)));
        state.note_resolved(
            person,
            Resolved {
                homeserver: homeserver.clone(),
                signed_at,
                resolved_at: u64::try_from(now_micros() / 1000).unwrap_or(0),
            },
        );
        Ok(state
            .people
            .get(person)
            .and_then(|known| known.homeserver.clone())
            .unwrap_or(homeserver))
    }

    /// Reads a person seen for the first time as pubky-app's crawler does: their graph whole, their activity newest
    /// first back to the window's start. A homeserver or person backing off is left for a later round; a failure backs
    /// them off as the loop would.
    async fn catch_up(&self, person: &str) -> Result<(), ReaderError> {
        let user: PublicKey = person
            .parse()
            .map_err(|_| ReaderError::Person(format!("{person} is not a public key")))?;
        let (known_home, looked_up) = {
            let state = self.state();
            state.people.get(person).map_or((None, false), |known| {
                (known.homeserver.clone(), known.resolved.is_some())
            })
        };
        let homeserver = match known_home {
            Some(homeserver) if looked_up => homeserver,
            // Known only from where an index holds their graph: look them up once, so the files written name where to
            // fetch them from, and read on where they are known if the lookup fails.
            Some(homeserver) => match self.look_up(person, &user).await {
                Ok(now) => now,
                Err(error) => {
                    debug!(person, %error, "Lookup failed; reading on the homeserver the indexes name");
                    homeserver
                }
            },
            None => self.look_up(person, &user).await?,
        };
        if self.hs_backoff.should_skip(&homeserver) || self.not_found.consume_skip(&user).await {
            debug!(
                person,
                homeserver, "Backing off; caught up in a later round"
            );
            return Ok(());
        }

        let read = tokio::time::timeout(
            self.options.budget,
            self.read_whole(person, &user, &homeserver),
        )
        .await;
        let caught = match read {
            Ok(Ok(caught)) => {
                self.not_found.record_success(&user).await;
                caught
            }
            Ok(Err(error)) => {
                if error.should_not_retry_now() {
                    self.hs_backoff.record_failure(&homeserver);
                } else if error.is_not_found() {
                    self.not_found.record_failure(&user).await;
                }
                return Err(error);
            }
            Err(_) => {
                return Err(ReaderError::Person(format!(
                    "catching {person} up took over {:?}",
                    self.options.budget
                )))
            }
        };
        debug!(
            person,
            homeserver,
            graph_head = caught.graph_head,
            activity_floor = caught.activity_floor,
            activity_head = caught.activity_head,
            "Caught a person up"
        );

        let mut state = self.state();
        let known = state.people.entry(person.to_owned()).or_default();
        // Moved or forgotten while reading: what was read belongs to a reading that no longer stands.
        if known.homeserver.as_deref() != Some(homeserver.as_str()) || known.caught_up {
            return Ok(());
        }
        known.caught_up = true;
        known.graph_head = caught.graph_head;
        known.activity_floor = caught.activity_floor;
        known.activity_head = caught.activity_head;
        known.runs.clear();
        state.fold(person, caught.runs);
        Ok(())
    }

    /// The reads of a catch-up, at most [`ReaderOptions::max_catch_up_events`] events, each page moving on.
    async fn read_whole(
        &self,
        person: &str,
        user: &PublicKey,
        homeserver: &str,
    ) -> Result<CaughtUp, ReaderError> {
        let hs = PubkyId::try_from(homeserver)
            .map_err(|_| ReaderError::Person(format!("{homeserver} is not a homeserver key")))?;
        let limit = self.options.limit;
        let too_many = || {
            ReaderError::Person(format!(
                "{person} has over {} events to catch up on",
                self.options.max_catch_up_events
            ))
        };

        // Their newest event: both groups are read at least up to it.
        let newest = self
            .read_one(&hs, user, None, &[PUBLIC_ROOT], 1, true)
            .await?
            .first()
            .map_or(0, |event| event.cursor);

        let mut events = Vec::new();
        let mut graph_head = newest;
        let mut cursor = None;
        loop {
            let page = self
                .read_one(&hs, user, cursor, &GRAPH_PATHS, limit, false)
                .await?;
            check_page(homeserver, person, cursor, &page, false)?;
            let full = page.len() == usize::from(limit);
            if let Some(last) = page.last() {
                graph_head = graph_head.max(last.cursor);
                cursor = Some(last.cursor);
            }
            events.extend(page);
            if events.len() > self.options.max_catch_up_events {
                return Err(too_many());
            }
            if !full {
                break;
            }
        }

        let budget = self
            .options
            .max_catch_up_events
            .saturating_sub(events.len());
        let window = self
            .read_window(&hs, person, user, newest, None, Held::default(), budget)
            .await?;
        let activity_floor = window.tail;
        let activity_head = window
            .events
            .iter()
            .map(|event| event.cursor)
            .fold(newest, u64::max);
        events.extend(window.events);

        let runs: Vec<Run> = [
            run_of(person, homeserver, GRAPH_GROUP, 0, graph_head, &events),
            run_of(
                person,
                homeserver,
                ACTIVITY_GROUP,
                activity_floor,
                activity_head,
                &events,
            ),
        ]
        .into_iter()
        .flatten()
        .collect();
        Ok(CaughtUp {
            runs,
            graph_head,
            activity_floor,
            activity_head,
        })
    }

    /// Where the window starts now (µs since the epoch).
    fn window_start(&self) -> i64 {
        let span = i64::try_from(self.options.window_days.saturating_mul(86_400_000_000))
            .unwrap_or(i64::MAX);
        now_micros().saturating_sub(span)
    }

    /// Reads `person`'s posts and tags newest first, from their newest event or from `below` down (the event at it
    /// included: a window that started there left it out), down to where pubky-app's crawler stops a window read: the
    /// start the homeserver's clock places, once it places one; their stream start; or just above the first path past
    /// a cap. `top` is where the range read ends, their newest event or `below`. While the last dated post read lies
    /// inside the window, their own dates say it goes on, so the read goes on past the clock's start. At most `budget`
    /// events are kept.
    #[allow(clippy::too_many_arguments)]
    async fn read_window(
        &self,
        hs: &PubkyId,
        person: &str,
        user: &PublicKey,
        top: u64,
        below: Option<u64>,
        held: Held,
        budget: usize,
    ) -> Result<Window, ReaderError> {
        let homeserver = hs.as_ref();
        let start = self.window_start();
        let limit = self.options.limit;
        let mut kept: Vec<HsStreamEvent> = Vec::new();
        let mut paths: HashSet<String> = HashSet::new();
        let mut rendered = 0;
        let mut dating = false;
        let mut cursor = below.map(|below| below.saturating_add(1));
        // Every event above `low` is read.
        let mut low = top;
        // Ends at the stop, or at `reached` when events kept lie below the stop, all read down to `reached`.
        let end = |kept: Vec<HsStreamEvent>, stop: u64, reached: u64| {
            let below_stop = kept.last().is_some_and(|event| event.cursor <= stop);
            let tail = if below_stop { reached } else { stop };
            // A person whose newest post lies before the window's start holds none of it.
            Window {
                events: kept,
                tail: tail.min(top),
            }
        };
        loop {
            let page = self
                .read_one(hs, user, cursor, &ACTIVITY_PATHS, limit, true)
                .await?;
            check_page(homeserver, person, cursor, &page, true)?;
            let full = page.len() == usize::from(limit);
            let cutoff = self.state().cutoff(homeserver, start);
            let now = now_micros();
            for event in &page {
                cursor = Some(event.cursor);
                let dated = (event.event_type == EventType::Put)
                    .then(|| dated_micros(event.path()))
                    .flatten()
                    .filter(|&at| at <= now.saturating_add(CLOCK_SKEW_MICROS));
                if let Some(at) = dated {
                    dating = at >= start;
                }
                if let Some(stop) = cutoff.filter(|_| !dating) {
                    if event.cursor <= stop {
                        return Ok(end(kept, stop, event.cursor));
                    }
                }
                if !paths.contains(event.path()) {
                    let renders = renders_in(event.path(), start);
                    let past_cap = held.paths + paths.len() >= self.options.window_max_paths
                        || (renders && held.rendered + rendered >= self.options.window_max_entries);
                    if past_cap {
                        return Ok(Window {
                            events: kept,
                            tail: event.cursor,
                        });
                    }
                    paths.insert(event.path().to_owned());
                    if renders {
                        rendered += 1;
                    }
                }
                kept.push(event.clone());
                if kept.len() > budget {
                    return Err(ReaderError::Person(format!(
                        "{person} has over {} events to catch up on",
                        self.options.max_catch_up_events
                    )));
                }
            }
            if let Some(last) = page.last() {
                low = last.cursor.saturating_sub(1);
            }
            let stop = cutoff.filter(|_| !dating);
            if let Some(stop) = stop.filter(|&stop| low <= stop) {
                return Ok(end(kept, stop, low));
            }
            if low == 0 {
                return Ok(end(kept, 0, 0));
            }
            if full {
                continue;
            }
            // A short page proves nothing below it: a stream ends the same way on a database error or a cut body. One
            // forward read from the stop asks for their first event above it: one above everything read proves
            // nothing lies between. Otherwise the window ends at what was read, above the clock's start, and
            // `settle_windows` reads on below it.
            let from = stop.unwrap_or(0);
            let first = self
                .read_one(
                    hs,
                    user,
                    (from > 0).then_some(from),
                    &ACTIVITY_PATHS,
                    1,
                    false,
                )
                .await?;
            return Ok(match first.first() {
                Some(first) if first.cursor <= low => Window {
                    events: kept,
                    tail: low,
                },
                _ => end(kept, from, low),
            });
        }
    }

    /// Reads on below their window's start the people whose window starts above where the homeserver's clock places
    /// the start: read down to a start placed lower since, as reads of others dated more of its log, or stopped short
    /// by a read that proved nothing. Each start once a pass; one stopped short is tried again the next pass, as
    /// pubky-app's next sync does. A homeserver whose clock knows no date yet, as after a restart, waits for one:
    /// without it every window would read on to its stream start.
    async fn settle_windows(&self) {
        let mut asked: HashMap<String, u64> = HashMap::new();
        loop {
            let start = self.window_start();
            let short: Vec<(String, String, u64, Held)> = {
                let state = self.state();
                state
                    .people
                    .iter()
                    .filter(|(person, known)| {
                        known.caught_up
                            && known.activity_floor > 0
                            && asked.get(*person) != Some(&known.activity_floor)
                            && state.store.users_of(person).next().is_some()
                    })
                    .filter_map(|(person, known)| {
                        let homeserver = known.homeserver.clone()?;
                        // No start placed by a clock that knows dates: the window may lie below all of them.
                        let clock = state
                            .clocks
                            .get(&homeserver)
                            .filter(|clock| !clock.is_empty())?;
                        let lower = clock
                            .cutoff(start)
                            .is_none_or(|cutoff| cutoff < known.activity_floor);
                        let held = held_of(known, start);
                        let at_cap = held.rendered >= self.options.window_max_entries
                            || held.paths >= self.options.window_max_paths;
                        (lower && !at_cap)
                            .then(|| (person.clone(), homeserver, known.activity_floor, held))
                    })
                    .collect()
            };
            if short.is_empty() {
                return;
            }
            for (person, homeserver, floor, held) in short {
                asked.insert(person.clone(), floor);
                if self.hs_backoff.should_skip(&homeserver) {
                    continue;
                }
                if let Err(error) = self.read_below(&person, &homeserver, floor, held).await {
                    warn!(
                        person,
                        ?error,
                        "Reading a person's window on failed; trying again next round"
                    );
                    if error.should_not_retry_now() {
                        self.hs_backoff.record_failure(&homeserver);
                    }
                }
            }
        }
    }

    /// Reads `person`'s window on below `floor`, and folds what it read.
    async fn read_below(
        &self,
        person: &str,
        homeserver: &str,
        floor: u64,
        held: Held,
    ) -> Result<(), ReaderError> {
        let user: PublicKey = person
            .parse()
            .map_err(|_| ReaderError::Person(format!("{person} is not a public key")))?;
        let hs = PubkyId::try_from(homeserver)
            .map_err(|_| ReaderError::Person(format!("{homeserver} is not a homeserver key")))?;
        let read = self.read_window(
            &hs,
            person,
            &user,
            floor,
            Some(floor),
            held,
            self.options.max_catch_up_events,
        );
        let window = tokio::time::timeout(self.options.budget, read)
            .await
            .map_err(|_| {
                ReaderError::Person(format!(
                    "reading {person}'s window took over {:?}",
                    self.options.budget
                ))
            })??;
        let mut state = self.state();
        let Some(known) = state.people.get_mut(person) else {
            return Ok(());
        };
        // Moved, forgotten or read again meanwhile: this read continues a reading that no longer stands.
        if !known.caught_up
            || known.homeserver.as_deref() != Some(homeserver)
            || known.activity_floor != floor
        {
            return Ok(());
        }
        known.activity_floor = window.tail;
        let runs: Vec<Run> = run_of(
            person,
            homeserver,
            ACTIVITY_GROUP,
            window.tail,
            floor,
            &window.events,
        )
        .into_iter()
        .collect();
        state.fold(person, runs);
        Ok(())
    }

    /// One person's events under `paths` from `cursor`.
    async fn read_one(
        &self,
        hs: &PubkyId,
        user: &PublicKey,
        cursor: Option<u64>,
        paths: &[&str],
        limit: u16,
        reverse: bool,
    ) -> Result<Vec<HsStreamEvent>, ReaderError> {
        let read = self
            .client
            .events_under(hs, &[(user.clone(), cursor)], paths, limit, reverse)
            .await?;
        let events = match read.users.into_iter().next() {
            Some((_, events)) => events?,
            None => Vec::new(),
        };
        self.state().date(hs.as_ref(), &events);
        Ok(events)
    }
}

/// Takes what the loaded indexes hold of `person` as the reader's own reading of them: the union of every index's
/// runs of them on the homeserver they are read on. They count as caught up when their graph reaches back to the
/// stream's start and their activity has a range. Returns the users whose indexes it gave runs to.
fn adopt(state: &mut State, person: &str) -> Vec<String> {
    let Some(homeserver) = state
        .people
        .get(person)
        .and_then(|known| known.homeserver.clone())
    else {
        return Vec::new();
    };
    let mut held: BTreeMap<String, Vec<Run>> = BTreeMap::new();
    for seed in state
        .store
        .users_of(person)
        .map(str::to_owned)
        .collect::<Vec<_>>()
    {
        let Some(loaded) = state.store.get(&seed) else {
            continue;
        };
        for (key, runs) in loaded.index.runs_of(person) {
            if key.homeserver == homeserver {
                held.entry(key.group.clone())
                    .or_default()
                    .extend(runs.iter().cloned());
            }
        }
    }
    let mut compacted = BTreeMap::new();
    for (group, runs) in held {
        match compact_runs(&runs) {
            Ok(runs) => {
                compacted.insert(group, runs);
            }
            Err(error) => {
                warn!(person, %error, "Users' indexes disagree about a person; reading them again");
                return Vec::new();
            }
        }
    }
    let top = |group: &str| {
        compacted
            .get(group)
            .and_then(|runs| coverage_of_runs(runs).ok())
            .and_then(|coverage| coverage.last().copied())
    };
    let (Some(graph), Some(activity)) = (top(GRAPH_GROUP), top(ACTIVITY_GROUP)) else {
        return Vec::new();
    };
    if graph.tail.0 != 0 {
        return Vec::new();
    }
    let runs: Vec<Run> = compacted.values().flatten().cloned().collect();
    if let Some(known) = state.people.get_mut(person) {
        known.caught_up = true;
        known.graph_head = graph.head.0;
        known.activity_floor = activity.tail.0;
        known.activity_head = activity.head.0;
        known.runs = compacted;
    }
    // Every index whose circle holds them gets the union, which fills what one index missed.
    let users: Vec<String> = state.store.users_of(person).map(str::to_owned).collect();
    for user in &users {
        if let Err(error) = state.add_to(user, person, &runs) {
            warn!(user, person, %error, "Runs contradict a user's index; left out of it");
        }
    }
    users
}

/// Reads `author`'s post `post_id` and profile whole, on `home` or the homeserver their record names: the homeserver,
/// and every event under the post's folder and at the profile.
async fn read_leaf(
    client: &dyn HomeserverClient,
    author: &str,
    post_id: &str,
    home: Option<String>,
    limit: u16,
) -> Result<(String, Vec<HsStreamEvent>), ReaderError> {
    let user: PublicKey = author
        .parse()
        .map_err(|_| ReaderError::Person(format!("{author} is not a public key")))?;
    let homeserver = match home {
        Some(homeserver) => homeserver,
        None => client
            .resolve_own_record(&user)
            .await
            .map_err(|error| ReaderError::Person(format!("resolving {author}: {error}")))?
            .homeserver()
            .ok_or_else(|| ReaderError::Person(format!("{author} publishes no homeserver")))?
            .to_string(),
    };
    let hs = PubkyId::try_from(homeserver.as_str())
        .map_err(|_| ReaderError::Person(format!("{homeserver} is not a homeserver key")))?;
    let folder = post_folder(post_id);
    let paths = [folder.as_str(), PROFILE_PATH];
    let mut events = Vec::new();
    let mut cursor = None;
    // A post's versions and a profile are a few events: a leaf longer than this is cut where it stops.
    for _ in 0..MAX_LEAF_PAGES {
        let read = client
            .events_under(&hs, &[(user.clone(), cursor)], &paths, limit, false)
            .await?;
        let page = match read.users.into_iter().next() {
            Some((_, page)) => page?,
            None => Vec::new(),
        };
        check_page(&homeserver, author, cursor, &page, false)?;
        let full = page.len() == usize::from(limit);
        cursor = page.last().map(|event| event.cursor).or(cursor);
        events.extend(page);
        if !full {
            break;
        }
    }
    Ok((homeserver, events))
}

/// Most pages one leaf read takes.
const MAX_LEAF_PAGES: usize = 4;

/// Whether `key`, a leaf in `index`, is still kept: the newest post pointing at it (`dates`), else the post itself, was
/// made inside the window starting at `start` (µs). A profile leaf is kept while a post leaf of its author is.
fn leaf_live(
    index: &UserIndex,
    dates: Option<&HashMap<ScopeKey, i64>>,
    key: &ScopeKey,
    start: i64,
) -> bool {
    let date_of = |key: &ScopeKey| {
        dates
            .and_then(|dates| dates.get(key).copied())
            .or_else(|| post_micros(key.group.strip_prefix("post:")?))
    };
    if key.group == PROFILE_LEAF {
        return index
            .scopes
            .keys()
            .filter(|other| other.author == key.author && other.group.starts_with("post:"))
            .any(|other| date_of(other).is_some_and(|date| date >= start));
    }
    date_of(key).is_some_and(|date| date >= start)
}

/// Drops the leaves no longer kept from every index, with their dates: all of them while leaves are off.
/// A dropped leaf is noted for the writer, which rewrites the files holding it: soon when leaves are off, as pubky-app
/// refuses those files.
fn prune_leaves(state: &mut State, start: i64) {
    let State {
        store,
        leaf_dates,
        leaf_dropped,
        changes,
        leaves,
        ..
    } = state;
    let seeds: Vec<String> = store.seeds().map(str::to_owned).collect();
    for seed in seeds {
        let dates = leaf_dates.get(&seed);
        let Some(index) = store.get(&seed).map(|loaded| &loaded.index) else {
            continue;
        };
        let dead: Vec<ScopeKey> = index
            .scopes
            .keys()
            .filter(|key| is_leaf_group(&key.group))
            .filter(|key| !*leaves || !leaf_live(index, dates, key, start))
            .cloned()
            .collect();
        if dead.is_empty() {
            continue;
        }
        if let Some(index) = store.index_mut(&seed) {
            for key in &dead {
                index.scopes.remove(key);
            }
        }
        if let Some(dates) = leaf_dates.get_mut(&seed) {
            for key in &dead {
                dates.remove(key);
            }
        }
        leaf_dropped.entry(seed.clone()).or_default().extend(dead);
        let urgency = if *leaves {
            Urgency::Later
        } else {
            Urgency::Soon
        };
        let noted = changes.entry(seed).or_insert(urgency);
        *noted = (*noted).max(urgency);
    }
}

/// The posts a post body replies to or embeds, `(author, post id)`.
fn posts_of(body: &[u8]) -> Vec<(String, String)> {
    let Ok(serde_json::Value::Object(fields)) = serde_json::from_slice::<serde_json::Value>(body)
    else {
        return Vec::new();
    };
    ["parent", "embed"]
        .iter()
        .filter_map(|field| match fields.get(*field)? {
            serde_json::Value::String(uri) => Some(uri.as_str()),
            serde_json::Value::Object(embed) => embed.get("uri")?.as_str(),
            _ => None,
        })
        .filter_map(post_target)
        .collect()
}

/// The authors of what a post or tag body points at: a post's parent and embed, a tag's target. Social v1 gives each
/// as a `pubky://<author>/...` URI; the older posts' embed is an object holding one.
/// Whether a post's `content` mentions `user`, as pubky-app writes a mention: `pubky<key>` or `pk:<key>`.
fn mentions(body: &[u8], user: &str) -> bool {
    let Ok(serde_json::Value::Object(fields)) = serde_json::from_slice::<serde_json::Value>(body)
    else {
        return false;
    };
    fields
        .get("content")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|content| {
            content.contains(&format!("pubky{user}")) || content.contains(&format!("pk:{user}"))
        })
}

fn targets_of(body: &[u8]) -> Vec<String> {
    let Ok(serde_json::Value::Object(fields)) = serde_json::from_slice::<serde_json::Value>(body)
    else {
        return Vec::new();
    };
    ["parent", "embed", "uri"]
        .iter()
        .filter_map(|field| match fields.get(*field)? {
            serde_json::Value::String(uri) => Some(uri.as_str()),
            serde_json::Value::Object(embed) => embed.get("uri")?.as_str(),
            _ => None,
        })
        .filter_map(|uri| uri.strip_prefix("pubky://")?.split('/').next())
        .map(str::to_owned)
        .collect()
}

/// The newest lookup of `person` any index recorded, by when the PKARR record it read was signed.
fn resolved_of(store: &IndexStore, person: &str) -> Option<Resolved> {
    store
        .users_of(person)
        .filter_map(|seed| store.get(seed)?.index.resolved.get(person).cloned())
        .max_by_key(|resolved| (resolved.signed_at, resolved.resolved_at))
}

/// The homeserver a person is read on, from the indexes, with when the PKARR record naming it was signed (ms): the
/// newest resolution a writer recorded, else the one homeserver an index holds their graph on (signed at 0, unknown).
fn home_of(store: &IndexStore, person: &str) -> Option<(String, u64)> {
    let mut newest: Option<(u64, String)> = None;
    let mut graph_on = None;
    for seed in store.users_of(person) {
        let Some(loaded) = store.get(seed) else {
            continue;
        };
        if let Some(resolved) = loaded.index.resolved.get(person) {
            if newest
                .as_ref()
                .is_none_or(|(signed_at, _)| resolved.signed_at > *signed_at)
            {
                newest = Some((resolved.signed_at, resolved.homeserver.clone()));
            }
        }
        if let Some(homeserver) = loaded.index.graph_homeserver(person) {
            graph_on = Some(homeserver.to_owned());
        }
    }
    newest
        .map(|(signed_at, homeserver)| (homeserver, signed_at))
        .or(graph_on.map(|homeserver| (homeserver, 0)))
}

/// The mark of an event read: the event, as files name the highest one read on a homeserver.
fn mark_of(event: &HsStreamEvent) -> Mark {
    Mark {
        cursor: crate::index::Cursor(event.cursor),
        author: event.owner().z32(),
        event_type: match event.event_type {
            EventType::Put => crate::index::EventType::Put,
            EventType::Del => crate::index::EventType::Del,
        },
        path: event.path().to_owned(),
        hash: event
            .content_hash()
            .map(|hash| base64::engine::general_purpose::STANDARD.encode(hash)),
    }
}

/// 8 base-36 digits, different for every call in this process.
fn name_part() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos() as u64)
        ^ CALLS
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut value = seed.wrapping_mul(0xbf58_476d_1ce4_e5b9) % 36u64.pow(8);
    let mut digits = [b'0'; 8];
    for digit in digits.iter_mut().rev() {
        *digit = b"0123456789abcdefghijklmnopqrstuvwxyz"[(value % 36) as usize];
        value /= 36;
    }
    String::from_utf8(digits.to_vec()).unwrap_or_default()
}

/// The name of a homeserver's log read for the first time (pubky-app `contactEpoch`).
fn contact_epoch(now_ms: i64) -> String {
    format!("c{}.{}", now_ms.max(0), name_part())
}

/// The name of the log after a restore of the log named `previous`: newer than it, whatever the clock says (pubky-app
/// `restoreEpoch`).
fn restore_epoch(previous: &str, now_ms: i64) -> String {
    let after = previous
        .strip_prefix('r')
        .and_then(|rest| rest.split_once('.'))
        .and_then(|(ms, _)| ms.parse::<i64>().ok())
        .map_or(0, |ms| ms + 1);
    format!("r{}.{}", after.max(now_ms.max(0)), name_part())
}

fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_micros()).unwrap_or(i64::MAX)
        })
}

/// What a read failed on.
#[derive(Debug, thiserror::Error)]
pub enum ReaderError {
    #[error(transparent)]
    Homeserver(#[from] HsError),
    #[error("{hs_id} sent {user_id} an event at {cursor}, at or below {cursor_floor}")]
    OutOfOrder {
        hs_id: String,
        user_id: String,
        cursor: u64,
        cursor_floor: u64,
    },
    #[error("{hs_id} sent, on {expected_user_id}'s stream, an event of {event_user_id}")]
    UserIdMismatch {
        hs_id: String,
        expected_user_id: String,
        event_user_id: String,
    },
    #[error("{0}")]
    Person(String),
}

impl ReadError for ReaderError {
    /// A failed `/events-stream` stops the homeserver's run, as in the watcher: the homeserver is down, not the
    /// person.
    fn should_not_retry_now(&self) -> bool {
        let Self::Homeserver(error) = self else {
            return false;
        };
        error.op == HsOp::UserEvents
            && matches!(
                error.kind,
                HsErrorKind::ServerError(..)
                    | HsErrorKind::Transport(_)
                    | HsErrorKind::Timeout
                    | HsErrorKind::RateLimited(_)
            )
    }

    fn is_not_found(&self) -> bool {
        matches!(self, Self::Homeserver(error) if matches!(error.kind, HsErrorKind::NotFound(_)))
    }

    fn cursor_out_of_order(hs_id: &str, user_id: &str, cursor: u64, cursor_floor: u64) -> Self {
        Self::OutOfOrder {
            hs_id: hs_id.into(),
            user_id: user_id.into(),
            cursor,
            cursor_floor,
        }
    }

    fn user_id_mismatch(hs_id: &str, expected_user_id: &str, event_user_id: String) -> Self {
        Self::UserIdMismatch {
            hs_id: hs_id.into(),
            expected_user_id: expected_user_id.into(),
            event_user_id,
        }
    }
}

#[async_trait::async_trait]
impl crate::writer::IndexSource for NookReader {
    fn snapshot(&self, seed: &str) -> Option<crate::writer::Snapshot> {
        let state = self.state();
        let loaded = state.store.get(seed)?;
        let members = loaded.circle.clone();
        let start = self.window_start();
        let dates = state.leaf_dates.get(seed);
        let scopes: BTreeMap<_, _> = loaded
            .index
            .scopes
            .iter()
            .filter(|(key, _)| {
                if is_leaf_group(&key.group) {
                    self.options.leaves && leaf_live(&loaded.index, dates, key, start)
                } else {
                    members.contains_key(&key.author)
                }
            })
            .map(|(key, runs)| (key.clone(), runs.clone()))
            .collect();
        let named: HashSet<&str> = scopes.keys().map(|key| key.homeserver.as_str()).collect();
        // A homeserver the reader read is named by its own log; one it only knows from the files, by theirs. The mark
        // is the higher of the two: runs came from both, and a mark lies at or above every run, however the reader's
        // first read of the homeserver and the files' runs fell in time.
        let homeservers = named
            .iter()
            .filter_map(|homeserver| {
                let loaded_row = loaded.index.homeservers.get(*homeserver);
                let mut row = state.logs.get(*homeserver).or(loaded_row)?.clone();
                if let Some(loaded_row) = loaded_row {
                    crate::store::raise_mark(&mut row, loaded_row);
                }
                Some((homeserver.to_string(), row))
            })
            .collect();
        let clocks = named
            .iter()
            .filter_map(|homeserver| {
                Some((
                    homeserver.to_string(),
                    state.clocks.get(*homeserver)?.clone(),
                ))
            })
            .collect();
        let whole = members.keys().all(|user| {
            state
                .people
                .get(user)
                .is_some_and(|known| known.caught_up || known.tried)
        });
        Some(crate::writer::Snapshot {
            whole,
            seq: state.seqs.get(seed).copied().unwrap_or(0),
            dropped: state.leaf_dropped.get(seed).cloned().unwrap_or_default(),
            seed: seed.to_owned(),
            hops: state.store.hops(),
            window_days: self.options.window_days as f64,
            // The reader's own lookups first, then what the loaded files recorded of a member it has not looked up.
            resolved: members
                .keys()
                .filter_map(|user| {
                    let resolved = state
                        .people
                        .get(user)
                        .and_then(|known| known.resolved.as_ref())
                        .or_else(|| loaded.index.resolved.get(user))?;
                    Some((user.clone(), resolved.clone()))
                })
                .collect(),
            members,
            homeservers,
            scopes,
            clocks,
        })
    }

    fn dropped_written(&self, seed: &str, dropped: &BTreeSet<ScopeKey>) {
        let mut state = self.state();
        if let Some(held) = state.leaf_dropped.get_mut(seed) {
            held.retain(|key| !dropped.contains(key));
            if held.is_empty() {
                state.leaf_dropped.remove(seed);
            }
        }
    }

    /// Checks each homeserver's mark once, then adds the runs of the homeservers that hold theirs. A homeserver that
    /// answered without the marked event was restored: its runs stay out. One that did not answer leaves the file
    /// pending.
    async fn take_in(&self, seed: &str, files: &[IndexFile]) -> crate::writer::TakenIn {
        // Per homeserver, each mark checked and its answer: two files can name different events at one cursor.
        let mut checks: Vec<(String, Mark, MarkCheck)> = Vec::new();
        let mut taken = crate::writer::TakenIn::default();
        for file in files {
            let mut left_out = HashSet::new();
            let mut refuted = false;
            for row in &file.homeservers {
                let Some(mark) = &row.mark else {
                    continue;
                };
                let known = checks
                    .iter()
                    .find(|(homeserver, checked, _)| {
                        *homeserver == row.homeserver && checked == mark
                    })
                    .map(|(_, _, check)| *check);
                let check = match known {
                    Some(check) => check,
                    None => {
                        let check = self.check_mark(&row.homeserver, mark).await;
                        checks.push((row.homeserver.clone(), mark.clone(), check));
                        check
                    }
                };
                match check {
                    MarkCheck::Holds => {}
                    MarkCheck::Refuted => {
                        refuted = true;
                        left_out.insert(row.homeserver.clone());
                    }
                    // Its runs wait out of the index; the fold stops, so the file stays to be taken in again.
                    MarkCheck::Unknown => {
                        taken.pending = true;
                        left_out.insert(row.homeserver.clone());
                    }
                }
            }
            let start = self.window_start();
            let runs: Vec<Run> = file
                .runs
                .iter()
                .filter(|run| !left_out.contains(&run.homeserver))
                // A leaf no longer kept stays out: the fold rewrites the files without it.
                .filter(|run| !is_leaf_group(&run.group) || self.keeps_leaf(&run.group, start))
                .cloned()
                .collect();
            let mut state = self.state();
            let applied = match state.store.add_runs(seed, &runs) {
                Ok(()) => {
                    // The runs keep the log they were read from and its mark, which the Nook's files then name.
                    for row in &file.homeservers {
                        if !left_out.contains(&row.homeserver) {
                            state.store.note_homeserver(seed, row);
                            // The reader's own row names the log in the Nook's files: it too must mark these runs.
                            if let Some(log) = state.logs.get_mut(&row.homeserver) {
                                crate::store::raise_mark(log, row);
                            }
                        }
                    }
                    !refuted && left_out.is_empty()
                }
                Err(error) => {
                    warn!(seed, writer = file.writer, %error, "A file contradicts the index; left out");
                    false
                }
            };
            for member in &file.members {
                if let Some(resolved) = &member.resolved {
                    state.place(
                        &member.user,
                        Some((resolved.homeserver.clone(), resolved.signed_at)),
                    );
                    state.note_resolved(&member.user, resolved.clone());
                }
            }
            state.grow(vec![seed.to_owned()]);
            taken.applied.push(applied);
        }
        taken
    }
}

/// The loop's lookups, answered from the reader's memory.
struct Lookups {
    state: Arc<Mutex<State>>,
}

impl Lookups {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait::async_trait]
impl HomeserverUsers<ReaderError> for Lookups {
    async fn users_on(&self, hs_id: &str) -> Result<Vec<String>, ReaderError> {
        let state = self.state();
        let mut people: Vec<String> = state
            .people
            .iter()
            .filter(|(person, known)| {
                known.caught_up
                    && known.homeserver.as_deref() == Some(hs_id)
                    && state.store.users_of(person).next().is_some()
            })
            .map(|(person, _)| person.clone())
            .collect();
        people.sort();
        Ok(people)
    }
}

#[async_trait::async_trait]
impl UserCursors<ReaderError> for Lookups {
    async fn read(&self, user_ids: &[&str], _hs_id: &str) -> Result<Vec<u64>, ReaderError> {
        let mut state = self.state();
        Ok(user_ids
            .iter()
            .map(|person| {
                let known = state.people.entry((*person).to_owned()).or_default();
                known.from = known.resume();
                known.pending.clear();
                known.from
            })
            .collect())
    }

    /// Folds the events handled since the run read `user_id` from into runs `(from, cursor]` of both groups (the
    /// activity one above the window's floor), into every index whose circle holds them.
    async fn write(&self, user_id: &str, hs_id: &str, cursor: u64) -> Result<(), ReaderError> {
        let mut state = self.state();
        let Some(known) = state.people.get_mut(user_id) else {
            return Ok(());
        };
        let events = std::mem::take(&mut known.pending);
        // Forgotten or moved during the run: the reading these events continue no longer stands.
        if !known.caught_up || known.homeserver.as_deref() != Some(hs_id) {
            return Ok(());
        }
        let from = known.from;
        let activity_tail = from.max(known.activity_floor);
        let runs: Vec<Run> = [
            run_of(user_id, hs_id, GRAPH_GROUP, from, cursor, &events),
            run_of(
                user_id,
                hs_id,
                ACTIVITY_GROUP,
                activity_tail,
                cursor,
                &events,
            ),
        ]
        .into_iter()
        .flatten()
        .collect();
        known.graph_head = known.graph_head.max(cursor);
        known.activity_head = known.activity_head.max(cursor);
        known.from = cursor;
        state.note_aims(user_id, hs_id, &runs);
        state.fold(user_id, runs);
        Ok(())
    }
}

#[async_trait::async_trait]
impl ReadsHere<ReaderError> for Lookups {
    async fn reads_here(&self, user_id: &str, hs_id: &PubkyId) -> Result<bool, ReaderError> {
        let state = self.state();
        Ok(state
            .people
            .get(user_id)
            .and_then(|known| known.homeserver.as_deref())
            == Some(hs_id.as_ref()))
    }
}

#[async_trait::async_trait]
impl UserEvents<ReaderError> for Lookups {
    async fn handle(
        &self,
        hs_id: &str,
        user_id: &str,
        event: &HsStreamEvent,
    ) -> Result<(), ReaderError> {
        if group_of(event.path()).is_none() {
            return Ok(());
        }
        let mut state = self.state();
        state.date(hs_id, [event]);
        if let Some(known) = state.people.get_mut(user_id) {
            known.pending.push(event.clone());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

    use nexus_hs_reader::homeserver::GroupedEvents;
    use nexus_hs_reader::pkdns::{PkdnsHomeserverResolver, PkdnsRecord};
    use nexus_hs_reader::PubkyClientResult;
    use pubky::{Keypair, PubkyResource};

    use super::*;
    use crate::index::{Cursor, Entry, HomeserverRow, Resolved};
    use crate::store::FOLLOWS_PREFIX;

    /// Every read times out.
    const TIMEOUT: u8 = 0;
    /// Every read answers with one event that is not the one asked for.
    const OTHER_EVENT: u8 = 1;
    /// Every read answers with the same full page.
    const REPEAT: u8 = 2;
    /// Every read answers with no events: full, as if another user filled the limit, or not.
    const EMPTY_FULL: u8 = 3;
    const EMPTY: u8 = 4;

    /// A homeserver client answering every stream read as `mode` says, counting the reads.
    struct Scripted {
        mode: AtomicU8,
        reads: AtomicUsize,
        /// Bodies by `pubky://<owner><path>`, answered by `get_resource`; anything else is a timeout.
        bodies: std::sync::Mutex<HashMap<String, Vec<u8>>>,
        /// Body reads never answer.
        hang: std::sync::atomic::AtomicBool,
    }

    impl Scripted {
        fn new(mode: u8) -> Arc<Self> {
            Arc::new(Self {
                mode: AtomicU8::new(mode),
                reads: AtomicUsize::new(0),
                bodies: std::sync::Mutex::new(HashMap::new()),
                hang: std::sync::atomic::AtomicBool::new(false),
            })
        }

        fn body(&self, owner: &str, path: &str, body: serde_json::Value) {
            self.bodies.lock().unwrap().insert(
                format!("pubky://{owner}{path}"),
                body.to_string().into_bytes(),
            );
        }

        fn answer(
            &self,
            hs: &PubkyId,
            users: &[PublicKey],
            limit: u16,
        ) -> Result<GroupedEvents, HsError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let (count, full) = match self.mode.load(Ordering::SeqCst) {
                TIMEOUT => {
                    return Err(HsError::new(hs, HsOp::UserEvents, HsErrorKind::Timeout));
                }
                OTHER_EVENT => (1, false),
                REPEAT => (u64::from(limit), true),
                EMPTY_FULL => (0, true),
                _ => (0, false),
            };
            let page = |user: &PublicKey| -> Vec<HsStreamEvent> {
                (1..=count)
                    .map(|cursor| {
                        let path = format!("{FOLLOWS_PREFIX}x{cursor}.json");
                        let resource = PubkyResource::new(user.clone(), path).unwrap();
                        HsStreamEvent::new(EventType::Put, &resource, cursor)
                    })
                    .collect()
            };
            Ok(GroupedEvents {
                users: users
                    .iter()
                    .map(|user| (user.clone(), Ok(page(user))))
                    .collect(),
                full,
            })
        }
    }

    #[async_trait::async_trait]
    impl PkdnsHomeserverResolver for Scripted {
        async fn resolve_record(&self, _: &PublicKey) -> PubkyClientResult<PkdnsRecord> {
            Ok(PkdnsRecord::Missing)
        }
    }

    #[async_trait::async_trait]
    impl HomeserverClient for Scripted {
        async fn poll_events(&self, _: &PubkyId, _: u64, _: u16) -> Result<Vec<String>, HsError> {
            unimplemented!()
        }

        async fn user_events(
            &self,
            _: &PubkyId,
            _: &PublicKey,
            _: u64,
            _: u16,
        ) -> Result<Vec<HsStreamEvent>, HsError> {
            unimplemented!()
        }

        async fn user_events_grouped(
            &self,
            hs: &PubkyId,
            users: &[(PublicKey, u64)],
            limit: u16,
        ) -> Result<GroupedEvents, HsError> {
            let users: Vec<PublicKey> = users.iter().map(|(user, _)| user.clone()).collect();
            self.answer(hs, &users, limit)
        }

        async fn events_under(
            &self,
            hs: &PubkyId,
            users: &[(PublicKey, Option<u64>)],
            _: &[&str],
            limit: u16,
            _: bool,
        ) -> Result<GroupedEvents, HsError> {
            let users: Vec<PublicKey> = users.iter().map(|(user, _)| user.clone()).collect();
            self.answer(hs, &users, limit)
        }

        async fn get_resource(
            &self,
            hs: &PubkyId,
            resource: &PubkyResource,
        ) -> Result<Vec<u8>, HsError> {
            if self.hang.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            let key = format!("pubky://{}{}", resource.owner.z32(), resource.path);
            self.bodies
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .ok_or_else(|| HsError::new(hs, HsOp::GetResource, HsErrorKind::Timeout))
        }

        async fn get_blob(
            &self,
            _: Option<&PubkyId>,
            _: &PubkyResource,
        ) -> Result<Vec<u8>, HsError> {
            unimplemented!()
        }
    }

    fn key() -> String {
        Keypair::random().public_key().z32()
    }

    fn follows(author: &str, homeserver: &str, head: u64, followees: &[&str]) -> Run {
        Run {
            author: author.into(),
            homeserver: homeserver.into(),
            group: GRAPH_GROUP.into(),
            tail: Cursor(0),
            head: Cursor(head),
            entries: followees
                .iter()
                .map(|followee| Entry::Record {
                    path: format!("{FOLLOWS_PREFIX}{followee}.json"),
                    cursor: Cursor(1),
                    hash: None,
                })
                .collect(),
        }
    }

    fn reader(client: Arc<Scripted>) -> NookReader {
        let options = ReaderOptions {
            limit: 2,
            ..ReaderOptions::default()
        };
        NookReader::new(client, options, 2)
    }

    /// `person` as already read on `homeserver`, with `runs`, and held in their own index so the reader keeps them.
    fn caught_up(reader: &NookReader, person: &str, homeserver: &str, runs: Vec<Run>) {
        let mut state = reader.state();
        state.store.insert(UserIndex::empty(person));
        let mut held: BTreeMap<String, Vec<Run>> = BTreeMap::new();
        for run in runs {
            held.entry(run.group.clone()).or_default().push(run);
        }
        state.people.insert(
            person.to_owned(),
            Person {
                homeserver: Some(homeserver.to_owned()),
                caught_up: true,
                graph_head: 5,
                activity_head: 5,
                runs: held,
                ..Person::default()
            },
        );
    }

    /// Alice follows Bob, who follows Carol: Bob is one hop from Alice, Carol two.
    fn alice_bob_carol(reader: &NookReader, hs: &str) -> (String, String, String) {
        let (alice, bob, carol) = (key(), key(), key());
        let mut index = UserIndex::empty(&alice);
        index
            .add_runs(&[
                follows(&alice, hs, 5, &[&bob]),
                follows(&bob, hs, 5, &[&carol]),
            ])
            .unwrap();
        reader.state().store.insert(index);
        assert_eq!(reader.state().hop(&alice, &carol), Some(2));
        (alice, bob, carol)
    }

    fn activity(author: &str, homeserver: &str, path: &str) -> Run {
        Run {
            author: author.into(),
            homeserver: homeserver.into(),
            group: ACTIVITY_GROUP.into(),
            tail: Cursor(5),
            head: Cursor(6),
            entries: vec![Entry::Record {
                path: path.into(),
                cursor: Cursor(6),
                hash: None,
            }],
        }
    }

    /// A timestamp id for `micros`, as a post's id.
    fn timestamp_id(micros: i64) -> String {
        const DIGITS: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        let bits = (micros as u128) << 1;
        (0..13)
            .rev()
            .map(|i| DIGITS[((bits >> (5 * i)) & 31) as usize] as char)
            .collect()
    }

    fn post_path(id: &str) -> String {
        format!("/pub/social/v1/posts/{id}/{id}.json")
    }

    fn leaf_reader(client: Arc<Scripted>, leaves: bool) -> NookReader {
        let options = ReaderOptions {
            limit: 2,
            leaves,
            ..ReaderOptions::default()
        };
        NookReader::new(client, options, 2)
    }

    /// Alice follows Bob, who follows Carol; Olga is in no circle. A post of Bob's replying to Olga asks for her post as
    /// Alice's leaf; one replying to Carol, in the circle, or Carol's own reply to Olga (two hops out), asks for none.
    #[tokio::test]
    async fn a_near_reply_to_an_outsider_asks_for_their_post_as_a_leaf() {
        let client = Scripted::new(EMPTY);
        let reader = leaf_reader(client.clone(), true);
        let hs = key();
        let (alice, bob, carol) = alice_bob_carol(&reader, &hs);
        let olga = key();
        let olga_post = timestamp_id(now_micros() - 60_000_000);
        let to_olga = pubky_social_specs::post_uri_builder(olga.clone(), olga_post.clone());
        let to_carol = pubky_social_specs::post_uri_builder(carol.clone(), olga_post.clone());
        let (bobs, bobs_other, carols) = (
            post_path(&timestamp_id(now_micros())),
            post_path(&timestamp_id(now_micros() + 1)),
            post_path(&timestamp_id(now_micros() + 2)),
        );
        client.body(
            &bob,
            &bobs,
            serde_json::json!({"content": "hi", "kind": "short", "parent": to_olga}),
        );
        client.body(&bob, &bobs_other, serde_json::json!({"content": "hi", "kind": "short", "embed": {"kind": "short", "uri": to_carol}}));
        client.body(
            &carol,
            &carols,
            serde_json::json!({"content": "hi", "kind": "short", "parent": to_olga}),
        );

        reader.state().note_aims(
            &bob,
            &hs,
            &[activity(&bob, &hs, &bobs), activity(&bob, &hs, &bobs_other)],
        );
        reader
            .state()
            .note_aims(&carol, &hs, &[activity(&carol, &hs, &carols)]);
        reader.check_aims(&watch::channel(false).1).await;
        assert_eq!(
            reader.state().to_leaf,
            vec![LeafAsk {
                author: olga,
                post_id: olga_post,
                user: alice,
                pointed_at: dated_micros(&bobs).unwrap(),
            }]
        );
    }

    /// With leaves off, a post of someone the user follows is never read for one.
    #[test]
    fn with_leaves_off_a_near_post_is_not_read() {
        let reader = leaf_reader(Scripted::new(EMPTY), false);
        let hs = key();
        let (_, bob, _) = alice_bob_carol(&reader, &hs);
        let post = post_path(&timestamp_id(now_micros()));
        reader
            .state()
            .note_aims(&bob, &hs, &[activity(&bob, &hs, &post)]);
        assert!(reader.state().to_check.is_empty());
    }

    /// Olga's post and profile as read on her homeserver.
    fn olgas_leaf(olga: &Keypair, post_id: &str) -> Vec<HsStreamEvent> {
        let event = |path: &str, cursor| {
            let resource = PubkyResource::new(olga.public_key(), path).unwrap();
            HsStreamEvent::new(nexus_hs_reader::EventType::Put, &resource, cursor)
                .with_content_hash([cursor as u8; 32])
        };
        vec![event(PROFILE_PATH, 2), event(&post_path(post_id), 3)]
    }

    fn leaf_groups(reader: &NookReader, seed: &str) -> Vec<String> {
        let snapshot = crate::writer::IndexSource::snapshot(reader, seed).unwrap();
        snapshot
            .scopes
            .keys()
            .filter(|key| is_leaf_group(&key.group))
            .map(|key| key.group.clone())
            .collect()
    }

    /// The leaf read goes into the index of the user who asked, is written while the post pointing at it is inside
    /// the window, and is dropped once it leaves it. A leaf with no known pointer, as one taken in from a file, is
    /// dated by its own post.
    #[test]
    fn a_leaf_is_written_while_the_post_pointing_at_it_is_in_the_window() {
        let reader = leaf_reader(Scripted::new(EMPTY), true);
        let hs = key();
        let (alice, _, _) = alice_bob_carol(&reader, &hs);
        let olga = Keypair::random();
        let old_post = timestamp_id(now_micros() - 90 * 86_400_000_000);
        let reply_at = now_micros();
        reader.leaf_read(LeafRead {
            author: olga.public_key().z32(),
            post_id: old_post.clone(),
            users: vec![(alice.clone(), reply_at)],
            read: Ok((key(), olgas_leaf(&olga, &old_post))),
        });
        assert_eq!(reader.take_changes().get(&alice), Some(&Urgency::Soon));
        assert_eq!(
            leaf_groups(&reader, &alice),
            ["post:".to_owned() + &old_post, "profile".to_owned()]
        );
        let snapshot = crate::writer::IndexSource::snapshot(&reader, &alice).unwrap();
        assert!(
            !snapshot.members.contains_key(&olga.public_key().z32()),
            "a leaf's author is no member"
        );

        // A new round keeps it while the reply is recent.
        prune_leaves(&mut reader.state(), reader.window_start());
        assert_eq!(leaf_groups(&reader, &alice).len(), 2);

        // Without the reply's date, the old post dates it: outside the window, dropped with its profile.
        reader.state().leaf_dates.clear();
        assert!(leaf_groups(&reader, &alice).is_empty());
        // A recent post taken in from a file, with no date known, is kept by its own.
        let pete = Keypair::random();
        let recent = timestamp_id(now_micros() - 86_400_000_000);
        let runs = leaf_runs(
            &pete.public_key().z32(),
            &key(),
            &recent,
            3,
            &olgas_leaf(&pete, &recent),
        );
        reader.state().store.add_runs(&alice, &runs).unwrap();
        assert_eq!(
            leaf_groups(&reader, &alice),
            ["post:".to_owned() + &recent, "profile".to_owned()]
        );
        prune_leaves(&mut reader.state(), reader.window_start());
        let held: Vec<String> = reader.with_index(&alice, |index| {
            index
                .unwrap()
                .scopes
                .keys()
                .filter(|key| is_leaf_group(&key.group))
                .map(|key| format!("{}/{}", key.author, key.group))
                .collect()
        });
        let pete = pete.public_key().z32();
        assert_eq!(
            held,
            [format!("{pete}/post:{recent}"), format!("{pete}/profile")]
        );
    }

    /// A fold takes another writer's files in: a leaf no longer kept stays out of memory, a live one goes in.
    #[tokio::test]
    async fn take_in_keeps_out_the_leaves_no_longer_kept() {
        let reader = leaf_reader(Scripted::new(EMPTY), true);
        let hs = key();
        let (alice, _, _) = alice_bob_carol(&reader, &hs);
        let (olga, pete) = (Keypair::random(), Keypair::random());
        let old = timestamp_id(now_micros() - 90 * 86_400_000_000);
        let recent = timestamp_id(now_micros());
        let mut runs = leaf_runs(
            &olga.public_key().z32(),
            &key(),
            &old,
            3,
            &olgas_leaf(&olga, &old),
        );
        runs.extend(leaf_runs(
            &pete.public_key().z32(),
            &key(),
            &recent,
            3,
            &olgas_leaf(&pete, &recent),
        ));
        let file = IndexFile {
            part: crate::index::Part::Delta { gen: 1, base: 0 },
            writer: "other".into(),
            written_at: 1,
            seed: alice.clone(),
            hops: 2,
            window_days: 30.0,
            members: Vec::new(),
            homeservers: Vec::new(),
            runs,
        };
        crate::writer::IndexSource::take_in(&reader, &alice, &[file]).await;
        let mut held: Vec<String> = reader.with_index(&alice, |index| {
            index
                .unwrap()
                .scopes
                .keys()
                .filter(|key| is_leaf_group(&key.group))
                .map(|key| key.group.clone())
                .collect()
        });
        held.sort();
        // Olga's profile goes when the round prunes it with her post.
        assert_eq!(
            held,
            [
                format!("post:{recent}"),
                "profile".to_owned(),
                "profile".to_owned()
            ]
        );
    }

    /// With leaves off, a leaf taken in from a file is neither written nor kept.
    #[test]
    fn with_leaves_off_no_leaf_is_written() {
        let reader = leaf_reader(Scripted::new(EMPTY), false);
        let hs = key();
        let (alice, _, _) = alice_bob_carol(&reader, &hs);
        let olga = Keypair::random();
        let post = timestamp_id(now_micros());
        let runs = leaf_runs(
            &olga.public_key().z32(),
            &key(),
            &post,
            3,
            &olgas_leaf(&olga, &post),
        );
        reader.state().store.add_runs(&alice, &runs).unwrap();
        assert!(leaf_groups(&reader, &alice).is_empty());
        prune_leaves(&mut reader.state(), reader.window_start());
        // Noted for the writer, soon: the app refuses the files holding it.
        assert_eq!(reader.take_changes().get(&alice), Some(&Urgency::Soon));
        let snapshot = crate::writer::IndexSource::snapshot(&reader, &alice).unwrap();
        assert_eq!(snapshot.dropped.len(), 2);
        crate::writer::IndexSource::dropped_written(&reader, &alice, &snapshot.dropped);
        let snapshot = crate::writer::IndexSource::snapshot(&reader, &alice).unwrap();
        assert!(snapshot.dropped.is_empty());
        assert!(reader.with_index(&alice, |index| {
            index
                .unwrap()
                .scopes
                .keys()
                .all(|key| !is_leaf_group(&key.group))
        }));
    }

    #[test]
    fn a_body_points_at_its_parent_embed_or_tagged_author() {
        let (alice, bob) = (key(), key());
        let reply = serde_json::json!({"content": "hi", "kind": "note", "parent": format!("pubky://{alice}/pub/social/v1/posts/0034ABCDEFGHJ/0034ABCDEFGHJ.json")});
        assert_eq!(
            targets_of(reply.to_string().as_bytes()),
            vec![alice.clone()]
        );
        let repost = serde_json::json!({"content": "", "kind": "note", "embed": {"kind": "short", "uri": format!("pubky://{bob}/pub/pubky.app/posts/0034ABCDEFGHJ")}});
        assert_eq!(targets_of(repost.to_string().as_bytes()), vec![bob.clone()]);
        let tag = serde_json::json!({"uri": format!("pubky://{alice}/pub/social/v1/profile.json"), "label": "friend", "created_at": 1});
        assert_eq!(targets_of(tag.to_string().as_bytes()), vec![alice]);
        assert!(targets_of(b"not json").is_empty());
        assert!(targets_of(br#"{"parent": "https://example.com/x"}"#).is_empty());
    }

    /// A post mentions a user as pubky-app writes a mention, in its content: `pubky<key>` or `pk:<key>`.
    #[test]
    fn a_mention_is_found_in_the_content() {
        let alice = key();
        let post = |content: String| {
            serde_json::json!({ "content": content, "kind": "short" }).to_string()
        };
        assert!(mentions(
            post(format!("hi pubky{alice}!")).as_bytes(),
            &alice
        ));
        assert!(mentions(post(format!("hi pk:{alice}")).as_bytes(), &alice));
        assert!(!mentions(post(format!("hi {alice}")).as_bytes(), &alice));
        assert!(!mentions(post("hi".into()).as_bytes(), &alice));
        assert!(!mentions(b"not json", &alice));
    }

    /// A reply by someone two hops out is soon for the user it answers once its body is read; one to someone else
    /// stays with the circle's changes, and a follow of the user is soon from its path alone.
    #[tokio::test]
    async fn a_reply_from_further_out_is_soon_for_the_user_it_answers() {
        let client = Scripted::new(EMPTY);
        let reader = reader(client.clone());
        let hs = key();
        let (alice, bob, carol) = alice_bob_carol(&reader, &hs);
        let (to_alice, to_bob) = (
            "/pub/social/v1/posts/0034ABCDEFGHJ/0034ABCDEFGHJ.json",
            "/pub/social/v1/posts/0034ABCDEFGHK/0034ABCDEFGHK.json",
        );
        client.body(&carol, to_alice, serde_json::json!({"content": "hi", "kind": "note", "parent": format!("pubky://{alice}/pub/social/v1/posts/0033ABCDEFGHJ/0033ABCDEFGHJ.json")}));
        client.body(&carol, to_bob, serde_json::json!({"content": "hi", "kind": "note", "parent": format!("pubky://{bob}/pub/social/v1/posts/0033ABCDEFGHJ/0033ABCDEFGHJ.json")}));

        reader
            .state()
            .note_aims(&carol, &hs, &[activity(&carol, &hs, to_bob)]);
        reader.check_aims(&watch::channel(false).1).await;
        assert_eq!(
            reader.take_changes().get(&alice),
            None,
            "not aimed at Alice"
        );

        reader
            .state()
            .note_aims(&carol, &hs, &[activity(&carol, &hs, to_alice)]);
        reader.check_aims(&watch::channel(false).1).await;
        assert_eq!(reader.take_changes().get(&alice), Some(&Urgency::Soon));

        reader
            .state()
            .note_aims(&carol, &hs, &[follows(&carol, &hs, 6, &[&alice])]);
        assert!(reader.state().to_check.is_empty(), "a follow needs no body");
        assert_eq!(reader.take_changes().get(&alice), Some(&Urgency::Soon));

        // Bob is one hop away: his changes are soon anyway, so nothing of his is read.
        reader
            .state()
            .note_aims(&bob, &hs, &[activity(&bob, &hs, to_alice)]);
        assert!(reader.state().to_check.is_empty());
    }

    /// Bodies that never answer hold a round up for [`CHECK_BUDGET`] at most, and not at all once shutdown is asked.
    #[tokio::test(start_paused = true)]
    async fn body_checks_stop_at_their_budget_or_at_shutdown() {
        let client = Scripted::new(EMPTY);
        client.hang.store(true, Ordering::SeqCst);
        let reader = reader(client);
        let hs = key();
        let (_, _, carol) = alice_bob_carol(&reader, &hs);
        let path = "/pub/social/v1/posts/0034ABCDEFGHJ/0034ABCDEFGHJ.json";
        let queue = || {
            let runs: Vec<Run> = (0..20).map(|_| activity(&carol, &hs, path)).collect();
            reader.state().note_aims(&carol, &hs, &runs);
        };

        queue();
        let start = tokio::time::Instant::now();
        reader.check_aims(&watch::channel(false).1).await;
        assert_eq!(start.elapsed(), CHECK_BUDGET);

        queue();
        let start = tokio::time::Instant::now();
        reader.check_aims(&watch::channel(true).1).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    fn circle(reader: &NookReader, seed: &str) -> Vec<String> {
        reader.with_store(|store| store.get(seed).unwrap().circle.keys().cloned().collect())
    }

    /// A slow homeserver at load time keeps a user's runs; once it answers without the marked event, every index
    /// drops what it holds of it.
    #[tokio::test]
    async fn a_failed_mark_check_keeps_the_runs_and_a_refuted_one_drops_them() {
        let client = Scripted::new(TIMEOUT);
        let reader = reader(client.clone());
        let (alice, carol, hs) = (key(), key(), key());
        let follow = format!("{FOLLOWS_PREFIX}{carol}.json");
        let mut index = UserIndex::empty(&alice);
        index
            .add_runs(&[follows(&alice, &hs, 5, &[&carol])])
            .unwrap();
        index.homeservers.insert(
            hs.clone(),
            HomeserverRow {
                homeserver: hs.clone(),
                epoch: "epoch".into(),
                mark: Some(Mark {
                    cursor: Cursor(5),
                    author: alice.clone(),
                    event_type: crate::index::EventType::Put,
                    path: follow,
                    hash: None,
                }),
            },
        );

        reader.add_user(index).await;
        let runs = |reader: &NookReader| {
            reader.with_index(&alice, |index| index.unwrap().runs_of(&alice).count())
        };
        assert_eq!(runs(&reader), 1, "a timed-out check refutes nothing");
        assert_eq!(reader.pending_marks().len(), 1);
        assert!(circle(&reader, &alice).contains(&carol));

        reader
            .state()
            .clocks
            .entry(hs.clone())
            .or_default()
            .add(1, 1, 2);
        client.mode.store(OTHER_EVENT, Ordering::SeqCst);
        reader.recheck_marks().await;
        assert_eq!(
            runs(&reader),
            0,
            "the homeserver no longer holds the marked event"
        );
        assert!(reader.pending_marks().is_empty());
        assert!(!circle(&reader, &alice).contains(&carol));
        assert!(
            !reader.state().clocks.contains_key(&hs),
            "the restored log's dates are forgotten with it"
        );
    }

    /// Runs taken in from files before the reader first reads their homeserver keep the files' higher mark in what
    /// the writer is given, under the reader's own name for the log.
    #[tokio::test]
    async fn the_snapshot_mark_covers_runs_taken_in_before_first_contact() {
        use crate::writer::IndexSource;
        let reader = reader(Scripted::new(EMPTY));
        let (alice, carol, hs) = (key(), key(), key());
        let mark = |cursor: u64| Mark {
            cursor: Cursor(cursor),
            author: alice.clone(),
            event_type: crate::index::EventType::Put,
            path: format!("{FOLLOWS_PREFIX}{carol}.json"),
            hash: None,
        };
        let mut index = UserIndex::empty(&alice);
        index
            .add_runs(&[follows(&alice, &hs, 50, &[&carol])])
            .unwrap();
        {
            let mut state = reader.state();
            state.store.insert(index);
            // As `take_in` leaves it: the files' row, whose mark held.
            state.store.note_homeserver(
                &alice,
                &HomeserverRow {
                    homeserver: hs.clone(),
                    epoch: "c1.phone".into(),
                    mark: Some(mark(50)),
                },
            );
            // Then the reader's first contact, at a lower event.
            state.logs.insert(
                hs.clone(),
                HomeserverRow {
                    homeserver: hs.clone(),
                    epoch: "c2.nook".into(),
                    mark: Some(mark(10)),
                },
            );
        }
        let snapshot = reader.snapshot(&alice).unwrap();
        let row = &snapshot.homeservers[&hs];
        assert_eq!(row.epoch, "c2.nook");
        assert_eq!(row.mark.as_ref().map(|mark| mark.cursor), Some(Cursor(50)));
    }

    /// The member rows of the files written name the homeserver the reader looked each member up on, so a device that
    /// loads them knows where to fetch their posts from; a member it did not look up keeps what a loaded file recorded.
    #[tokio::test]
    async fn the_files_written_name_where_the_reader_found_each_member() {
        use crate::writer::IndexSource;
        let reader = reader(Scripted::new(TIMEOUT));
        let (alice, hs, gone) = (key(), key(), key());
        // A run's entries go in path order.
        let mut followed = [key(), key()];
        followed.sort();
        let [carol, dave] = followed;
        let mut index = UserIndex::empty(&alice);
        index
            .add_runs(&[follows(&alice, &hs, 5, &[&carol, &dave])])
            .unwrap();
        let recorded = Resolved {
            homeserver: hs.clone(),
            signed_at: 3,
            resolved_at: 4,
        };
        index.resolved.insert(dave.clone(), recorded.clone());
        reader.add_user(index).await;
        {
            let mut state = reader.state();
            state.place(&carol, Some((hs.clone(), 7)));
            // A lookup that named a homeserver Carol is not read on is not hers.
            state.note_resolved(
                &carol,
                Resolved {
                    homeserver: gone.clone(),
                    signed_at: 9,
                    resolved_at: 9,
                },
            );
            state.note_resolved(
                &carol,
                Resolved {
                    homeserver: hs.clone(),
                    signed_at: 7,
                    resolved_at: 8,
                },
            );
        }
        let snapshot = reader.snapshot(&alice).unwrap();
        assert_eq!(
            snapshot.resolved.get(&carol),
            Some(&Resolved {
                homeserver: hs.clone(),
                signed_at: 7,
                resolved_at: 8,
            })
        );
        assert_eq!(snapshot.resolved.get(&dave), Some(&recorded));
        assert!(
            !snapshot.resolved.contains_key(&alice),
            "the seed was never looked up here: {:?}",
            snapshot.resolved
        );
    }

    /// A lookup one user's files recorded reaches the files of another user whose circle holds the same person.
    #[tokio::test]
    async fn a_lookup_one_users_files_recorded_reaches_another_users_files() {
        use crate::writer::IndexSource;
        let reader = reader(Scripted::new(TIMEOUT));
        let (alice, bob, carol, hs) = (key(), key(), key(), key());
        let recorded = Resolved {
            homeserver: hs.clone(),
            signed_at: 5,
            resolved_at: 6,
        };
        let mut index = UserIndex::empty(&alice);
        index
            .add_runs(&[follows(&alice, &hs, 5, &[&carol])])
            .unwrap();
        index.resolved.insert(carol.clone(), recorded.clone());
        reader.add_user(index).await;
        let mut index = UserIndex::empty(&bob);
        index.add_runs(&[follows(&bob, &hs, 5, &[&carol])]).unwrap();
        reader.add_user(index).await;

        let snapshot = reader.snapshot(&bob).unwrap();
        assert_eq!(snapshot.resolved.get(&carol), Some(&recorded));
    }

    /// Someone the reader cannot read counts once tried: the circle is whole, so a fold is not held back for good.
    #[tokio::test]
    async fn a_member_who_cannot_be_read_counts_once_tried() {
        use crate::writer::IndexSource;
        let reader = reader(Scripted::new(REPEAT));
        let (alice, carol, hs) = (key(), key(), key());
        let mut index = UserIndex::empty(&alice);
        index
            .add_runs(&[follows(&alice, &hs, 5, &[&carol])])
            .unwrap();
        reader.add_user(index).await;
        assert!(!reader.snapshot(&alice).unwrap().whole);

        // Every read fails: each is tried once this round, and none is caught up.
        reader.catch_up_all(&mut HashSet::new()).await;
        let state = reader.state();
        assert!(!state.people.values().any(|known| known.caught_up));
        drop(state);
        assert!(reader.snapshot(&alice).unwrap().whole);
    }

    /// A homeserver serving the same full page again stops the catch-up instead of filling memory.
    #[tokio::test]
    async fn a_repeated_page_stops_a_catch_up() {
        let client = Scripted::new(REPEAT);
        let reader = reader(client.clone());
        let (carol, hs) = (key(), key());
        {
            let mut state = reader.state();
            state.store.insert(UserIndex::empty(&carol));
            state.place(&carol, Some((hs.clone(), 0)));
        }
        let error = reader.catch_up(&carol).await.unwrap_err();
        assert!(matches!(error, ReaderError::OutOfOrder { .. }), "{error:?}");
        assert!(client.reads.load(Ordering::SeqCst) <= 3);
    }

    /// A catch-up that fails backs its homeserver off, and a homeserver backing off is not asked at all.
    #[tokio::test]
    async fn catch_up_follows_the_homeserver_backoff() {
        let client = Scripted::new(TIMEOUT);
        let reader = reader(client.clone());
        let (carol, hs) = (key(), key());
        {
            let mut state = reader.state();
            state.store.insert(UserIndex::empty(&carol));
            state.place(&carol, Some((hs.clone(), 0)));
        }
        assert!(reader.catch_up(&carol).await.is_err());
        assert!(reader.hs_backoff.should_skip(&hs));

        let reads = client.reads.load(Ordering::SeqCst);
        assert!(reader.catch_up(&carol).await.is_ok());
        assert_eq!(
            client.reads.load(Ordering::SeqCst),
            reads,
            "a backing-off homeserver is not asked"
        );
        assert!(!reader.state().people[&carol].caught_up);
    }

    /// A user added later, following someone the reader already holds, gains the people behind them too.
    #[tokio::test]
    async fn a_late_user_gains_the_people_behind_a_person_already_read() {
        let reader = reader(Scripted::new(TIMEOUT));
        let (alice, carol, dave, hs) = (key(), key(), key(), key());
        caught_up(
            &reader,
            &carol,
            &hs,
            vec![follows(&carol, &hs, 5, &[&dave])],
        );

        let mut index = UserIndex::empty(&alice);
        index
            .add_runs(&[follows(&alice, &hs, 5, &[&carol])])
            .unwrap();
        reader.add_user(index).await;
        let circle = circle(&reader, &alice);
        assert!(
            circle.contains(&carol) && circle.contains(&dave),
            "{circle:?}"
        );
    }

    /// Dropping the homeserver a person's graph was used from brings their graph on another homeserver into use: the
    /// people it follows join the circle and are read.
    #[tokio::test]
    async fn a_dropped_homeserver_reads_the_people_behind_the_graph_left() {
        let reader = reader(Scripted::new(TIMEOUT));
        let (alice, carol, dave, erin) = (key(), key(), key(), key());
        let (home, chosen, other) = (key(), key(), key());
        let mut index = UserIndex::empty(&alice);
        index
            .add_runs(&[
                follows(&alice, &home, 5, &[&carol]),
                follows(&carol, &chosen, 5, &[&dave]),
                follows(&carol, &other, 5, &[&erin]),
            ])
            .unwrap();
        index.resolved.insert(
            carol.clone(),
            Resolved {
                homeserver: chosen.clone(),
                signed_at: 10,
                resolved_at: 10,
            },
        );
        reader.add_user(index).await;
        assert!(circle(&reader, &alice).contains(&dave));

        reader.state().forget_homeserver(&chosen);
        let circle = circle(&reader, &alice);
        assert!(
            circle.contains(&erin) && !circle.contains(&dave),
            "{circle:?}"
        );
        assert!(
            reader.state().people.contains_key(&erin),
            "a person who joins a circle is someone the reader reads"
        );
    }

    /// An index recording that a person moved, signed after the record they are read by, moves them.
    #[tokio::test]
    async fn a_newer_resolution_moves_a_person() {
        let reader = reader(Scripted::new(TIMEOUT));
        let (bob, carol, old, new) = (key(), key(), key(), key());
        caught_up(&reader, &carol, &old, Vec::new());

        let mut index = UserIndex::empty(&bob);
        index
            .add_runs(&[follows(&bob, &old, 5, &[&carol])])
            .unwrap();
        index.resolved.insert(
            carol.clone(),
            Resolved {
                homeserver: new.clone(),
                signed_at: 10,
                resolved_at: 10,
            },
        );
        reader.add_user(index).await;
        let state = reader.state();
        let known = &state.people[&carol];
        assert_eq!(known.homeserver.as_deref(), Some(new.as_str()));
        assert!(
            !known.caught_up,
            "read again from the start on the new homeserver"
        );
    }

    /// The Nook's own users are read every round, however quiet; the people in their circles back off.
    #[tokio::test]
    async fn the_nooks_own_users_are_never_quiet() {
        let reader = reader(Scripted::new(EMPTY));
        let (alice, hs) = (key(), key());
        caught_up(&reader, &alice, &hs, Vec::new());
        reader.add_user(UserIndex::empty(&alice)).await;
        let (_stop, shutdown) = watch::channel(false);
        for _ in 0..3 {
            reader.round(&shutdown).await;
        }
        let alice_pk: PublicKey = alice.parse().unwrap();
        assert!(!reader.quiet.consume_skip(&alice_pk).await);
    }

    /// Removing a user drops their index and the people only their circle held; someone another user's circle holds
    /// stays read, and the removed user is no longer exempt from quiet backoff.
    #[tokio::test]
    async fn removing_a_user_drops_the_people_only_they_held() {
        let reader = reader(Scripted::new(TIMEOUT));
        let (alice, bob, carol, dave, hs) = (key(), key(), key(), key(), key());
        for person in [&carol, &dave] {
            caught_up(&reader, person, &hs, Vec::new());
            // `caught_up` indexes them as users too; here they are only people read.
            reader.state().store.remove(person);
        }
        // A run's entries are in path order.
        let mut followed = [carol.as_str(), dave.as_str()];
        followed.sort();
        let mut index = UserIndex::empty(&alice);
        index
            .add_runs(&[follows(&alice, &hs, 5, &followed)])
            .unwrap();
        reader.add_user(index).await;
        let mut index = UserIndex::empty(&bob);
        index.add_runs(&[follows(&bob, &hs, 5, &[&carol])]).unwrap();
        reader.add_user(index).await;

        assert!(reader.remove_user(&alice).await);
        assert!(!reader.remove_user(&alice).await, "removed once");
        reader.with_index(&alice, |index| assert!(index.is_none()));
        {
            let state = reader.state();
            assert!(state.people.contains_key(&carol), "bob still follows carol");
            assert!(
                !state.people.contains_key(&dave),
                "only alice followed dave"
            );
            assert!(state.store.users_of(&dave).next().is_none());
        }
        let alice_pk: PublicKey = alice.parse().unwrap();
        for _ in 0..20 {
            reader.quiet.record_empty(&alice_pk).await;
        }
        assert!(
            reader.quiet.consume_skip(&alice_pk).await,
            "backed off like anyone"
        );
    }

    /// Reading a user fails until they are caught up on a homeserver the reader does not back off from: a catch-up
    /// that failed or ran out of time keeps the Nook from holding their indexer lock.
    #[tokio::test]
    async fn reading_a_user_fails_until_they_are_caught_up() {
        let reader = reader(Scripted::new(EMPTY));
        let (alice, hs) = (key(), key());
        assert!(reader.reading_fails(&alice), "unknown");
        {
            let mut state = reader.state();
            state.store.insert(UserIndex::empty(&alice));
            state.place(&alice, Some((hs.clone(), 0)));
        }
        assert!(reader.reading_fails(&alice), "placed, never caught up");
        caught_up(&reader, &alice, &hs, Vec::new());
        assert!(!reader.reading_fails(&alice));
        reader.hs_backoff.record_failure(&hs);
        assert!(reader.reading_fails(&alice), "their homeserver backs off");
    }

    /// A user a capped grouped response brought nothing of is not taken for quiet; one an uncapped response brought
    /// nothing of is.
    #[tokio::test]
    async fn only_an_uncapped_empty_read_counts_as_quiet() {
        for (mode, quiet) in [(EMPTY_FULL, false), (EMPTY, true)] {
            let reader = reader(Scripted::new(mode));
            let (carol, hs) = (key(), key());
            caught_up(&reader, &carol, &hs, Vec::new());
            let (_stop, shutdown) = watch::channel(false);
            let outcomes = reader.round(&shutdown).await;
            assert!(outcomes.values().all(Result::is_ok), "{outcomes:?}");
            let carol_pk: PublicKey = carol.parse().unwrap();
            assert_eq!(
                reader.quiet.consume_skip(&carol_pk).await,
                quiet,
                "mode {mode}"
            );
        }
    }
}
