//! Circles: who a user's index covers, from the follow records in it (pubky-app's crawl, `nextHop` and `linksOf`).
//! Hop 0 is the user, hop 1 the users they follow, hop 2 the users those follow, up to the hops asked for.

use std::collections::{btree_map, BTreeMap};

use pubky::PublicKey;

use super::user_index::{ScopeKey, UserIndex};

/// Where social v1 keeps a user's follows: `<prefix><followee>.json`.
pub const FOLLOWS_PREFIX: &str = "/pub/social/v1/follows/";
/// The group follows are read in.
pub const GRAPH_GROUP: &str = "graph";

/// The followee a social v1 follow path names, `None` for any other path.
pub fn followee_of(path: &str) -> Option<&str> {
    let key = path.strip_prefix(FOLLOWS_PREFIX)?.strip_suffix(".json")?;
    key.parse::<PublicKey>().is_ok().then_some(key)
}

impl UserIndex {
    /// The homeserver `user`'s graph is read from: the one a writer resolved them to when the index holds their graph
    /// there, else the only homeserver it holds their graph on. `None` when it holds none, or several and no
    /// resolution picks one; the reader resolves them (N5b).
    pub fn graph_homeserver(&self, user: &str) -> Option<&str> {
        let mut homeservers = self
            .scopes_of(user, GRAPH_GROUP)
            .map(|key| key.homeserver.as_str());
        if let Some(resolved) = self.resolved.get(user) {
            if self
                .scopes_of(user, GRAPH_GROUP)
                .any(|key| key.homeserver == resolved.homeserver)
            {
                return Some(&resolved.homeserver);
            }
        }
        let first = homeservers.next()?;
        homeservers.next().is_none().then_some(first)
    }

    /// The users `user` follows, as the live records of their graph say, in path order.
    pub fn follows_of(&self, user: &str) -> Vec<String> {
        let Some(homeserver) = self.graph_homeserver(user) else {
            return Vec::new();
        };
        let key = ScopeKey {
            author: user.to_owned(),
            homeserver: homeserver.to_owned(),
            group: GRAPH_GROUP.to_owned(),
        };
        self.live(&key)
            .iter()
            .filter_map(|entry| followee_of(entry.path()).map(str::to_owned))
            .collect()
    }

    /// Every user within `hops` of the seed, with their hop: the seed at 0, each other user at the fewest follows
    /// from the seed.
    pub fn circle(&self, hops: u64) -> BTreeMap<String, u64> {
        let mut circle = BTreeMap::from([(self.seed.clone(), 0)]);
        let mut frontier = vec![self.seed.clone()];
        for hop in 1..=hops {
            let mut next = Vec::new();
            for user in &frontier {
                for followee in self.follows_of(user) {
                    if let btree_map::Entry::Vacant(slot) = circle.entry(followee) {
                        next.push(slot.key().clone());
                        slot.insert(hop);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        circle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "8pinxxgqs41n4aididenw5apqp1urfmzdztr8jt4abrkdn435ewo";

    #[test]
    fn names_the_followee_of_a_follow_path_only() {
        assert_eq!(
            followee_of(&format!("{FOLLOWS_PREFIX}{KEY}.json")),
            Some(KEY)
        );
        assert_eq!(followee_of(&format!("{FOLLOWS_PREFIX}{KEY}")), None);
        assert_eq!(followee_of(&format!("{FOLLOWS_PREFIX}bob.json")), None);
        assert_eq!(followee_of(&format!("/pub/pubky.app/follows/{KEY}")), None);
        assert_eq!(followee_of("/pub/social/v1/profile.json"), None);
    }
}
