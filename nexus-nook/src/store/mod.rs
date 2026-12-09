//! The Nook's users' indexes in memory: each user's saved index ([`UserIndex`]), their circle, and the reverse map
//! from each person to the users whose circle holds them, which tells the reader whose index an event goes into.

mod circles;
mod files;
mod user_index;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::index::{HomeserverRow, InvalidIndexInput, Run};

pub use circles::{followee_of, FOLLOWS_PREFIX, GRAPH_GROUP};
pub use files::{FileLock, IndexFiles, IndexWrites, MemoryFiles, SessionFiles, WriteError};
pub use user_index::{LoadReport, ScopeKey, UserIndex};

/// How far circles reach by default: the user, their follows, and the follows of those.
pub const DEFAULT_HOPS: u64 = 2;

/// A user's index and the circle it gives.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub index: UserIndex,
    pub circle: BTreeMap<String, u64>,
}

/// Every user's index, and who is in whose circle.
#[derive(Debug)]
pub struct IndexStore {
    hops: u64,
    users: HashMap<String, Loaded>,
    /// Per person, the users whose circle holds them.
    reverse: HashMap<String, BTreeSet<String>>,
}

impl Default for IndexStore {
    /// Circles of [`DEFAULT_HOPS`].
    fn default() -> Self {
        Self::new(DEFAULT_HOPS)
    }
}

impl IndexStore {
    pub fn new(hops: u64) -> Self {
        Self {
            hops,
            users: HashMap::new(),
            reverse: HashMap::new(),
        }
    }

    /// How many hops circles reach.
    pub fn hops(&self) -> u64 {
        self.hops
    }

    /// Holds `index` for its seed, replacing what was held, and works its circle out again.
    pub fn insert(&mut self, index: UserIndex) {
        let seed = index.seed.clone();
        self.remove(&seed);
        let circle = index.circle(self.hops);
        for person in circle.keys() {
            self.reverse
                .entry(person.clone())
                .or_default()
                .insert(seed.clone());
        }
        self.users.insert(seed, Loaded { index, circle });
    }

    /// Stops holding `seed`'s index; returns it.
    pub fn remove(&mut self, seed: &str) -> Option<UserIndex> {
        let loaded = self.users.remove(seed)?;
        for person in loaded.circle.keys() {
            if let Some(users) = self.reverse.get_mut(person) {
                users.remove(seed);
                if users.is_empty() {
                    self.reverse.remove(person);
                }
            }
        }
        Some(loaded.index)
    }

    /// Drops from every index what it holds of `homeserver` (see [`UserIndex::drop_homeserver`]). The circles are not
    /// worked out again: see [`IndexStore::recircle`], whose gains the caller has to read.
    pub fn drop_homeserver(&mut self, homeserver: &str) {
        for loaded in self.users.values_mut() {
            loaded.index.drop_homeserver(homeserver);
        }
    }

    /// The users whose indexes are held, in no order.
    pub fn seeds(&self) -> impl Iterator<Item = &str> {
        self.users.keys().map(String::as_str)
    }

    /// Adds runs to `seed`'s index (see [`UserIndex::add_runs`]). Their circle is not worked out again: see
    /// [`IndexStore::recircle`].
    pub fn add_runs(&mut self, seed: &str, runs: &[Run]) -> Result<(), InvalidIndexInput> {
        match self.users.get_mut(seed) {
            Some(loaded) => loaded.index.add_runs(runs),
            None => Ok(()),
        }
    }

    /// Works `seed`'s circle out again from their index, as after the follows in it changed, and returns the people
    /// it gained.
    pub fn recircle(&mut self, seed: &str) -> Vec<String> {
        let Some(loaded) = self.users.get_mut(seed) else {
            return Vec::new();
        };
        let circle = loaded.index.circle(self.hops);
        let old = std::mem::replace(&mut loaded.circle, circle.clone());
        for person in old.keys().filter(|person| !circle.contains_key(*person)) {
            if let Some(users) = self.reverse.get_mut(person) {
                users.remove(seed);
                if users.is_empty() {
                    self.reverse.remove(person);
                }
            }
        }
        let mut gained = Vec::new();
        for person in circle.keys().filter(|person| !old.contains_key(*person)) {
            self.reverse
                .entry(person.clone())
                .or_default()
                .insert(seed.to_owned());
            gained.push(person.clone());
        }
        gained
    }

    /// Records the row of a homeserver whose runs came into `seed`'s index from a file, unless the index has one.
    pub fn note_homeserver(&mut self, seed: &str, row: &HomeserverRow) {
        if let Some(loaded) = self.users.get_mut(seed) {
            loaded
                .index
                .homeservers
                .entry(row.homeserver.clone())
                .or_insert_with(|| row.clone());
        }
    }

    pub fn get(&self, seed: &str) -> Option<&Loaded> {
        self.users.get(seed)
    }

    /// The users whose circle holds `person`, in key order.
    pub fn users_of(&self, person: &str) -> impl Iterator<Item = &str> {
        self.reverse
            .get(person)
            .into_iter()
            .flatten()
            .map(String::as_str)
    }

    /// Everyone in some user's circle: the people the reader follows.
    pub fn people(&self) -> impl Iterator<Item = &str> {
        self.reverse.keys().map(String::as_str)
    }
}
