//! What the shared files hold of each scope as far as the Nook knows (pubky-app `savedIndex.known.ts`), so its delta
//! carries only the rest.
//!
//! pubky-app stamps every entry with the commit that wrote it, since its records can gain data after they are shared.
//! The Nook keeps no data, and an entry it holds never changes: a newer event of the path is a new entry at a higher
//! cursor, in a range the files did not hold. So the ranges the files hold, read from one log, say all of it.

use std::collections::BTreeMap;

use crate::index::merge::{normalize_coverage, Range};
use crate::index::Run;
use crate::store::ScopeKey;

/// What the files hold of one scope: the ranges, read from the log `epoch` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Known {
    pub epoch: String,
    pub ranges: Vec<Range>,
}

pub type KnownScopes = BTreeMap<ScopeKey, Known>;

impl Known {
    /// All of `runs`, read from the log `epoch` names: what a file written of them holds. `None` without runs.
    pub fn of(epoch: &str, runs: &[Run]) -> Option<Self> {
        let ranges = normalize_coverage(runs.iter().map(range_of)).ok()?;
        (!ranges.is_empty()).then(|| Self {
            epoch: epoch.to_owned(),
            ranges,
        })
    }

    /// Whether it holds the whole range of `run`.
    pub fn holds(&self, run: &Run) -> bool {
        self.ranges
            .iter()
            .any(|range| range.tail <= run.tail && run.head <= range.head)
    }

    /// With the ranges of `runs` added, when read from the same log; theirs alone from another.
    pub fn with(&self, epoch: &str, runs: &[Run]) -> Option<Self> {
        if self.epoch != epoch {
            return Self::of(epoch, runs);
        }
        let ranges =
            normalize_coverage(self.ranges.iter().copied().chain(runs.iter().map(range_of)))
                .ok()?;
        Some(Self {
            epoch: epoch.to_owned(),
            ranges,
        })
    }
}

fn range_of(run: &Run) -> Range {
    Range {
        tail: run.tail,
        head: run.head,
    }
}

/// The parts of `runs` (one scope, read from the log `epoch` names) that what is known lacks, each a valid run: every
/// stretch of a run's range outside the known ranges, with its entries. All of them when what is known was read from
/// another log. An empty stretch is sent too, as it says nothing happened there, which closes a gap or carries a
/// history further down; only one above every known range of the run, which just moves the head, is left out.
pub fn unknown_runs(known: Option<&Known>, epoch: &str, runs: &[Run]) -> Vec<Run> {
    let Some(known) = known.filter(|known| known.epoch == epoch) else {
        return runs.to_vec();
    };
    let mut out = Vec::new();
    for run in runs {
        let mut from = run.tail;
        let mut stretches = Vec::new();
        for range in &known.ranges {
            if range.head <= from || range.tail >= run.head {
                continue;
            }
            if range.tail > from {
                stretches.push((from, range.tail));
            }
            from = from.max(range.head);
        }
        if from < run.head {
            stretches.push((from, run.head));
        }
        for (tail, head) in stretches {
            let entries: Vec<_> = run
                .entries
                .iter()
                .filter(|entry| entry.cursor() > tail && entry.cursor() <= head)
                .cloned()
                .collect();
            if entries.is_empty() && head == run.head && tail != run.tail {
                continue;
            }
            out.push(Run {
                tail,
                head,
                entries,
                ..run.clone()
            });
        }
    }
    out
}

/// Of `known`, what files holding just `runs` hold: per scope, the ranges of its runs kept, a scope with none not.
pub fn kept_of(known: &KnownScopes, runs: &[Run]) -> KnownScopes {
    let mut kept: BTreeMap<ScopeKey, Vec<Run>> = BTreeMap::new();
    for run in runs {
        kept.entry(ScopeKey::of(run)).or_default().push(run.clone());
    }
    known
        .iter()
        .filter_map(|(key, one)| {
            let runs = kept.get(key)?;
            Some((key.clone(), Known::of(&one.epoch, runs)?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Cursor, Entry};

    fn run(tail: u64, head: u64, cursors: &[u64]) -> Run {
        Run {
            author: "a".into(),
            homeserver: "h".into(),
            group: "activity".into(),
            tail: Cursor(tail),
            head: Cursor(head),
            entries: cursors
                .iter()
                .map(|&cursor| Entry::Record {
                    path: format!("/p{cursor}"),
                    cursor: Cursor(cursor),
                    hash: None,
                })
                .collect(),
        }
    }

    fn spans(runs: &[Run]) -> Vec<(u64, u64, usize)> {
        runs.iter()
            .map(|run| (run.tail.0, run.head.0, run.entries.len()))
            .collect()
    }

    #[test]
    fn nothing_known_or_another_log_sends_everything() {
        let runs = [run(0, 10, &[5])];
        assert_eq!(spans(&unknown_runs(None, "e", &runs)), [(0, 10, 1)]);
        let known = Known::of("old", &runs).unwrap();
        assert_eq!(spans(&unknown_runs(Some(&known), "e", &runs)), [(0, 10, 1)]);
    }

    #[test]
    fn sends_what_grew_above_and_below() {
        let known = Known::of("e", &[run(10, 20, &[15])]).unwrap();
        let grown = [run(5, 30, &[7, 15, 25])];
        assert_eq!(
            spans(&unknown_runs(Some(&known), "e", &grown)),
            [(5, 10, 1), (20, 30, 1)]
        );
        // A head that moved with no event in the stretch sends nothing.
        let moved = [run(10, 40, &[15])];
        assert!(unknown_runs(Some(&known), "e", &moved).is_empty());
        assert!(unknown_runs(Some(&known), "e", &[run(10, 20, &[15])]).is_empty());
    }

    #[test]
    fn an_empty_stretch_between_known_ranges_is_sent() {
        let known = Known::of("e", &[run(0, 10, &[5]), run(20, 30, &[25])]).unwrap();
        let filled = [run(0, 30, &[5, 25])];
        assert_eq!(
            spans(&unknown_runs(Some(&known), "e", &filled)),
            [(10, 20, 0)]
        );
        // Below every known range it carries the history down.
        let known = Known::of("e", &[run(10, 20, &[15])]).unwrap();
        assert_eq!(
            spans(&unknown_runs(Some(&known), "e", &[run(0, 20, &[15])])),
            [(0, 10, 0)]
        );
    }

    #[test]
    fn a_new_scope_is_sent_even_when_empty() {
        let known = Known::of("e", &[run(10, 20, &[])]).unwrap();
        assert_eq!(
            spans(&unknown_runs(Some(&known), "e", &[run(30, 40, &[])])),
            [(30, 40, 0)]
        );
    }

    #[test]
    fn holds_and_grows() {
        let known = Known::of("e", &[run(10, 20, &[])]).unwrap();
        assert!(known.holds(&run(12, 20, &[])));
        assert!(!known.holds(&run(5, 20, &[])));
        let grown = known.with("e", &[run(20, 30, &[])]).unwrap();
        assert_eq!(grown.ranges.len(), 1);
        assert_eq!(grown.ranges[0].head, Cursor(30));
        assert_eq!(
            known.with("f", &[run(20, 30, &[])]).unwrap().ranges.len(),
            1
        );
    }
}
