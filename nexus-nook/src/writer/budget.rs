//! Keeping a file within its share of the folder's budget (pubky-app `fitToBudget`).
//!
//! pubky-app first drops the data of records, then halves windowed history. The Nook keeps no data, so it drops the
//! leaves first (a device fetches an outsider's post or profile when it shows it), then a hop's windowed scopes lose
//! the older half of their entries, farthest hop first, the seed's last, until the file fits or they are empty. Follows and profiles are never trimmed, so a file over budget with
//! only those left is written as it is. This trims what is written, never the index in memory.

use std::collections::{BTreeMap, BTreeSet};

use crate::index::layout::is_leaf_group;
use crate::index::merge::evict_below;
use crate::index::{encode, Cursor, IndexFile, IndexFileError, Run};
use crate::reader::ACTIVITY_GROUP;
use crate::store::ScopeKey;

/// The file's bytes within `budget` when trimming gets there, and the runs it kept.
pub fn fit_to_budget(
    mut file: IndexFile,
    budget: usize,
) -> Result<(Vec<u8>, Vec<Run>), IndexFileError> {
    let mut bytes = encode(&file)?;
    if bytes.len() <= budget {
        return Ok((bytes, file.runs));
    }
    if file.runs.iter().any(|run| is_leaf_group(&run.group)) {
        file.runs.retain(|run| !is_leaf_group(&run.group));
        bytes = encode(&file)?;
        if bytes.len() <= budget {
            return Ok((bytes, file.runs));
        }
    }
    let hop_of: BTreeMap<&str, u64> = file
        .members
        .iter()
        .map(|member| (member.user.as_str(), member.hop))
        .collect();
    let hops: BTreeSet<u64> = hop_of.values().copied().collect();
    let hops: Vec<(Vec<String>, u64)> = hops
        .into_iter()
        .rev()
        .map(|hop| {
            let users = hop_of
                .iter()
                .filter(|(_, &h)| h == hop)
                .map(|(user, _)| (*user).to_owned())
                .collect();
            (users, hop)
        })
        .collect();
    for (users, _) in hops {
        while let Some(halved) = halve(&file.runs, &users) {
            file.runs = halved;
            bytes = encode(&file)?;
            if bytes.len() <= budget {
                return Ok((bytes, file.runs));
            }
        }
    }
    Ok((bytes, file.runs))
}

/// The runs with the windowed scopes of `users` halved: each evicts the older half of its entries, or goes once it
/// has none. `None` when there is no such scope.
fn halve(runs: &[Run], users: &[String]) -> Option<Vec<Run>> {
    let mut picked: BTreeMap<ScopeKey, Vec<Run>> = BTreeMap::new();
    for run in runs {
        if run.group == ACTIVITY_GROUP && users.contains(&run.author) {
            picked
                .entry(ScopeKey::of(run))
                .or_default()
                .push(run.clone());
        }
    }
    if picked.is_empty() {
        return None;
    }
    let mut halved: BTreeMap<ScopeKey, Vec<Run>> = BTreeMap::new();
    for (key, scope) in picked {
        let mut cursors: Vec<Cursor> = scope
            .iter()
            .flat_map(|run| run.entries.iter().map(|entry| entry.cursor()))
            .collect();
        cursors.sort();
        let top = scope.iter().map(|run| run.head).max().unwrap_or(Cursor(0));
        let cutoff = if cursors.is_empty() {
            top
        } else {
            cursors[cursors.len().div_ceil(2) - 1]
        };
        halved.insert(key, evict_below(&scope, cutoff).unwrap_or_default());
    }
    let mut out = Vec::with_capacity(runs.len());
    let mut placed = BTreeSet::new();
    for run in runs {
        let key = ScopeKey::of(run);
        match halved.get(&key) {
            None => out.push(run.clone()),
            Some(replacement) => {
                if placed.insert(key) {
                    out.extend(replacement.iter().cloned());
                }
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Entry, Member, Part};

    fn run(author: &str, group: &str, entries: u64) -> Run {
        Run {
            author: author.into(),
            homeserver: "h".into(),
            group: group.into(),
            tail: Cursor(0),
            head: Cursor(entries * 10 + 1),
            entries: (1..=entries)
                .map(|i| Entry::Record {
                    path: format!("/pub/social/v1/posts/{author}{i:05}"),
                    cursor: Cursor(i * 10),
                    hash: None,
                })
                .collect(),
        }
    }

    fn file(runs: Vec<Run>) -> IndexFile {
        let member = |user: &str, hop| Member {
            user: user.into(),
            hop,
            resolved: None,
        };
        IndexFile {
            part: Part::Hot {
                shards: 0,
                folded: vec![],
                packs: vec![],
                cut: vec![],
            },
            writer: "w".into(),
            written_at: 1,
            seed: "seed".into(),
            hops: 2,
            window_days: 30.0,
            members: vec![member("seed", 0), member("near", 1), member("far", 2)],
            homeservers: vec![],
            runs,
        }
    }

    fn entries(runs: &[Run], author: &str, group: &str) -> usize {
        runs.iter()
            .filter(|run| run.author == author && run.group == group)
            .map(|run| run.entries.len())
            .sum()
    }

    #[test]
    fn a_file_that_fits_is_left_whole() {
        let runs = vec![run("far", "activity", 50)];
        let (_, kept) = fit_to_budget(file(runs.clone()), 1 << 20).unwrap();
        assert_eq!(kept, runs);
    }

    #[test]
    fn drops_the_leaves_before_any_activity() {
        let runs = vec![
            run("far", "activity", 200),
            run("outsider", "post:0034A0Z3XKS1G", 200),
            run("outsider", "profile", 1),
        ];
        let budget = encode(&file(vec![runs[0].clone()])).unwrap().len();
        let (bytes, kept) = fit_to_budget(file(runs.clone()), budget).unwrap();
        assert!(bytes.len() <= budget);
        assert_eq!(kept, vec![runs[0].clone()]);
    }

    #[test]
    fn trims_the_farthest_hops_activity_first_and_never_a_graph() {
        let runs = vec![
            run("seed", "activity", 200),
            run("far", "activity", 200),
            run("far", "graph", 200),
        ];
        // Files are compressed: the budget is what the file weighs without the far hop's activity.
        let without_far = vec![runs[0].clone(), runs[2].clone()];
        let budget = encode(&file(without_far)).unwrap().len();
        let (bytes, kept) = fit_to_budget(file(runs), budget).unwrap();
        assert!(bytes.len() <= budget);
        assert!(entries(&kept, "far", "activity") < 200);
        assert_eq!(entries(&kept, "seed", "activity"), 200);
        assert_eq!(entries(&kept, "far", "graph"), 200);

        let (_, kept) = fit_to_budget(file(kept.clone()), 1).unwrap();
        assert_eq!(entries(&kept, "seed", "activity"), 0);
        assert_eq!(entries(&kept, "far", "graph"), 200);
    }
}
