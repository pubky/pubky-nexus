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
//! start, which posts date by their timestamp ids.

mod runs;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nexus_hs_reader::homeserver::{HomeserverClient, HsError, HsErrorKind, HsOp, HsStreamEvent};
use nexus_hs_reader::key_based::{
    HomeserverUsers, KeyBasedReader, ReadError, ReadsHere, RunOutcome, UserCursors, UserEvents,
};
use nexus_hs_reader::{
    EventType, HomeserverBackoff, QuietBackoff, UserNotFoundBackoff, UserResumePoints,
};
use pubky::PublicKey;
use pubky_social_specs::PubkyId;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

pub use runs::{group_of, run_of, written_at_micros, ACTIVITY_GROUP, ACTIVITY_PATHS, GRAPH_PATHS};

use crate::index::merge::{compact_runs, coverage_of_runs};
use crate::index::{Mark, Run};
use crate::store::{IndexStore, UserIndex, GRAPH_GROUP};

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
}

impl Default for ReaderOptions {
    fn default() -> Self {
        Self {
            limit: 1000,
            window_days: 30,
            budget: Duration::from_secs(60),
            interval: Duration::from_secs(10),
        }
    }
}

/// One person the reader reads, and how far.
#[derive(Debug, Default)]
struct Person {
    /// The homeserver they are read on, once known.
    homeserver: Option<String>,
    /// Whether their scopes reach where the loop can read on from: their graph whole, their activity to the window.
    caught_up: bool,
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
}

impl State {
    /// Adds `runs` of `person` to the reader's own and to every index whose circle holds them, then works out again
    /// the circles of those users when the runs touched follows. Returns the people the circles gained.
    fn fold(&mut self, person: &str, runs: Vec<Run>) -> Vec<String> {
        if runs.is_empty() {
            return Vec::new();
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
            if let Err(error) = self.store.add_runs(user, &runs) {
                warn!(user, person, %error, "Runs contradict a user's index; left out of it");
            }
        }
        let follows_changed = runs
            .iter()
            .any(|run| run.group == GRAPH_GROUP && !run.entries.is_empty());
        if !follows_changed {
            return Vec::new();
        }
        let mut gained = Vec::new();
        for user in &users {
            for newcomer in self.store.recircle(user) {
                self.attach(user, &newcomer);
                gained.push(newcomer);
            }
        }
        gained
    }

    /// Gives `user`'s index what the reader holds of `person`, who just joined their circle; a person not read yet
    /// is caught up first.
    fn attach(&mut self, user: &str, person: &str) {
        let known = self.people.entry(person.to_owned()).or_default();
        if !known.caught_up {
            return;
        }
        let runs: Vec<Run> = known.runs.values().flatten().cloned().collect();
        if let Err(error) = self.store.add_runs(user, &runs) {
            warn!(user, person, %error, "Runs contradict a user's index; left out of it");
        }
    }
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
}

impl NookReader {
    pub fn new(client: Arc<dyn HomeserverClient>, options: ReaderOptions, hops: u64) -> Self {
        Self {
            client,
            options,
            state: Arc::new(Mutex::new(State {
                store: IndexStore::new(hops),
                people: HashMap::new(),
            })),
            hs_backoff: Arc::new(HomeserverBackoff::default()),
            quiet: Arc::new(QuietBackoff::default()),
            not_found: Arc::new(UserNotFoundBackoff::default()),
            resume_points: Arc::new(UserResumePoints::default()),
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

    /// Takes `index`, a user's loaded saved index, after checking its marks: what it holds of a homeserver whose mark
    /// the homeserver does not confirm is dropped and read again. Its circle's people are read from the next round.
    pub async fn add_user(&self, mut index: UserIndex) {
        let rows: Vec<(String, Mark)> = index
            .homeservers
            .values()
            .filter_map(|row| row.mark.clone().map(|mark| (row.homeserver.clone(), mark)))
            .collect();
        for (homeserver, mark) in rows {
            if !self.mark_holds(&homeserver, &mark).await {
                info!(
                    seed = index.seed,
                    homeserver,
                    cursor = mark.cursor.0,
                    "Mark not confirmed; reading again"
                );
                index.drop_homeserver(&homeserver);
            }
        }

        let mut state = self.state();
        let seed = index.seed.clone();
        state.store.insert(index);
        let circle: Vec<String> = state
            .store
            .get(&seed)
            .map(|loaded| loaded.circle.keys().cloned().collect())
            .unwrap_or_default();
        for person in circle {
            let homeserver = home_of(&state.store, &person);
            let known = state.people.entry(person.clone()).or_default();
            if known.homeserver.is_none() {
                known.homeserver = homeserver;
            }
            if known.caught_up {
                state.attach(&seed, &person);
            } else {
                adopt(&mut state, &person);
            }
        }
    }

    /// Whether `homeserver`'s log still holds the event of `mark`: if not, it was restored, and what a file read of it
    /// before may be gone.
    async fn mark_holds(&self, homeserver: &str, mark: &Mark) -> bool {
        let (Ok(hs), Ok(author)) = (
            PubkyId::try_from(homeserver),
            mark.author.parse::<PublicKey>(),
        ) else {
            return false;
        };
        let asked = [(author, Some(mark.cursor.0.saturating_sub(1)))];
        let read = self
            .client
            .events_under(&hs, &asked, &[mark.path.as_str()], 1, false)
            .await;
        let Ok(read) = read else {
            return false;
        };
        let Some((_, Ok(events))) = read.users.into_iter().next() else {
            return false;
        };
        let Some(event) = events.first() else {
            return false;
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
        event.cursor == mark.cursor.0 && event.path() == mark.path && same_type && same_hash
    }

    /// One round: catches up the people not read yet, then reads every homeserver once, each on its own task.
    /// Returns how each homeserver's run ended.
    pub async fn round(
        &self,
        shutdown: &watch::Receiver<bool>,
    ) -> BTreeMap<String, Result<RunOutcome, ReaderError>> {
        self.catch_up_all().await;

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
        // People the circles gained while reading are caught up now, so the next round reads them.
        self.catch_up_all().await;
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
    async fn catch_up_all(&self) {
        let mut tried = std::collections::HashSet::new();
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
            }
        }
    }

    /// Reads a person seen for the first time as pubky-app's crawler does: their graph whole, their activity newest
    /// first back to the window's start.
    async fn catch_up(&self, person: &str) -> Result<(), ReaderError> {
        let user: PublicKey = person
            .parse()
            .map_err(|_| ReaderError::Person(format!("{person} is not a public key")))?;
        let homeserver = {
            let state = self.state();
            state
                .people
                .get(person)
                .and_then(|known| known.homeserver.clone())
        };
        let homeserver = match homeserver {
            Some(homeserver) => homeserver,
            None => {
                let record = self
                    .client
                    .resolve_own_record(&user)
                    .await
                    .map_err(|error| ReaderError::Person(format!("resolving {person}: {error}")))?;
                let Some(homeserver) = record.homeserver() else {
                    return Err(ReaderError::Person(format!(
                        "{person} publishes no homeserver"
                    )));
                };
                homeserver.to_string()
            }
        };
        let hs = PubkyId::try_from(homeserver.as_str())
            .map_err(|_| ReaderError::Person(format!("{homeserver} is not a homeserver key")))?;
        let limit = self.options.limit;

        // Their newest event: both groups are read at least up to it.
        let newest = self
            .read_one(&hs, &user, None, &[PUBLIC_ROOT], 1, true)
            .await?
            .first()
            .map_or(0, |event| event.cursor);

        let mut events = Vec::new();
        let mut graph_head = newest;
        let mut cursor = None;
        loop {
            let page = self
                .read_one(&hs, &user, cursor, &GRAPH_PATHS, limit, false)
                .await?;
            let full = page.len() == usize::from(limit);
            if let Some(last) = page.last() {
                graph_head = graph_head.max(last.cursor);
                cursor = Some(last.cursor);
            }
            events.extend(page);
            if !full {
                break;
            }
        }

        let window_start = now_micros()
            - i64::try_from(self.options.window_days * 86_400_000_000).unwrap_or(i64::MAX);
        let mut activity_head = newest;
        let mut activity_floor = 0;
        let mut cursor = None;
        'pages: loop {
            let page = self
                .read_one(&hs, &user, cursor, &ACTIVITY_PATHS, limit, true)
                .await?;
            let full = page.len() == usize::from(limit);
            for event in page {
                activity_head = activity_head.max(event.cursor);
                cursor = Some(event.cursor);
                let before_window = event.event_type == EventType::Put
                    && written_at_micros(event.path()).is_some_and(|at| at < window_start);
                if before_window {
                    activity_floor = event.cursor;
                    break 'pages;
                }
                events.push(event);
            }
            if !full {
                break;
            }
        }

        let runs: Vec<Run> = [
            run_of(person, &homeserver, GRAPH_GROUP, 0, graph_head, &events),
            run_of(
                person,
                &homeserver,
                ACTIVITY_GROUP,
                activity_floor,
                activity_head,
                &events,
            ),
        ]
        .into_iter()
        .flatten()
        .collect();
        debug!(
            person,
            homeserver, graph_head, activity_floor, activity_head, "Caught a person up"
        );

        let mut state = self.state();
        let known = state.people.entry(person.to_owned()).or_default();
        known.homeserver = Some(homeserver);
        known.caught_up = true;
        known.graph_head = graph_head;
        known.activity_floor = activity_floor;
        known.activity_head = activity_head;
        known.runs.clear();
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
        match read.users.into_iter().next() {
            Some((_, events)) => Ok(events?),
            None => Ok(Vec::new()),
        }
    }
}

/// Takes what the loaded indexes hold of `person` as the reader's own reading of them: the union of every index's
/// runs of them on the homeserver they are read on. They count as caught up when their graph reaches back to the
/// stream's start and their activity has a range.
fn adopt(state: &mut State, person: &str) {
    let Some(homeserver) = state
        .people
        .get(person)
        .and_then(|known| known.homeserver.clone())
    else {
        return;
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
                return;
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
        return;
    };
    if graph.tail.0 != 0 {
        return;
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
    for user in users {
        if let Err(error) = state.store.add_runs(&user, &runs) {
            warn!(user, person, %error, "Runs contradict a user's index; left out of it");
        }
    }
}

/// The homeserver a person is read on, from the indexes: the newest PKARR resolution a writer recorded, else the one
/// homeserver an index holds their graph on.
fn home_of(store: &IndexStore, person: &str) -> Option<String> {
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
    newest.map(|(_, homeserver)| homeserver).or(graph_on)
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
        _hs_id: &str,
        user_id: &str,
        event: &HsStreamEvent,
    ) -> Result<(), ReaderError> {
        if group_of(event.path()).is_none() {
            return Ok(());
        }
        if let Some(known) = self.state().people.get_mut(user_id) {
            known.pending.push(event.clone());
        }
        Ok(())
    }
}
