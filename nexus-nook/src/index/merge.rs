//! How runs of one scope combine (pubky-app `merge.ts` and `coverage.ts`). Every file is a set of valid runs, so any
//! set of files merges into a truthful index: a missing or old file loses information, never makes the index wrong.
//!
//! The Nook keeps no record data, so of two copies of one event neither replaces the other: only the higher cursor
//! wins. pubky-app also lets a copy with data fill one without; files of both kinds still merge to the same entries.

use std::collections::HashMap;

use super::{compare_paths, short_hash, validate_run, Cursor, Entry, InvalidIndexInput, Run};

type Result<T> = std::result::Result<T, InvalidIndexInput>;

/// The cursor range `(tail, head]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub tail: Cursor,
    pub head: Cursor,
}

/// Sorts the ranges and merges overlapping and adjacent ones: `(a, b]` and `(b, c]` become `(a, c]`.
pub fn normalize_coverage(ranges: impl IntoIterator<Item = Range>) -> Result<Vec<Range>> {
    let mut sorted: Vec<Range> = ranges.into_iter().collect();
    if let Some(empty) = sorted.iter().find(|range| range.tail >= range.head) {
        return Err(InvalidIndexInput(format!(
            "range ({}, {}] is empty: tail must be below head",
            empty.tail, empty.head
        )));
    }
    sorted.sort_by_key(|range| range.tail);
    let mut coverage: Vec<Range> = Vec::new();
    for range in sorted {
        match coverage.last_mut() {
            Some(last) if range.tail <= last.head => last.head = last.head.max(range.head),
            _ => coverage.push(range),
        }
    }
    Ok(coverage)
}

/// Whether `cursor` is inside one of the ranges.
pub fn covers(coverage: &[Range], cursor: Cursor) -> bool {
    coverage
        .iter()
        .any(|range| range.tail < cursor && cursor <= range.head)
}

/// The uncovered ranges strictly between the lowest tail and the highest head.
pub fn gaps(coverage: &[Range]) -> Result<Vec<Range>> {
    let normalized = normalize_coverage(coverage.iter().copied())?;
    Ok(normalized
        .windows(2)
        .map(|pair| Range {
            tail: pair[0].head,
            head: pair[1].tail,
        })
        .collect())
}

/// The ranges the runs cover.
pub fn coverage_of_runs(runs: &[Run]) -> Result<Vec<Range>> {
    normalize_coverage(runs.iter().map(|run| Range {
        tail: run.tail,
        head: run.head,
    }))
}

/// Two entries of one path at one cursor: both tombstones, or records whose hashes match, a 16-byte hash matching the
/// full one it starts, a missing hash matching any.
pub fn same_event(a: &Entry, b: &Entry) -> bool {
    match (a, b) {
        (Entry::Tombstone { .. }, Entry::Tombstone { .. }) => true,
        (Entry::Record { hash: a, .. }, Entry::Record { hash: b, .. }) => match (a, b) {
            (Some(a), Some(b)) => short_hash(a) == short_hash(b),
            _ => true,
        },
        _ => false,
    }
}

/// Whether `incoming` replaces `current` for their path: the higher cursor wins.
pub fn replaces(current: Option<&Entry>, incoming: &Entry) -> bool {
    current.is_none_or(|current| incoming.cursor() > current.cursor())
}

/// What runs of one scope merge to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedRuns {
    /// The highest-cursor entry of every path, record or tombstone, in path order.
    pub entries: Vec<Entry>,
    /// The winners that are records inside `trusted`, in path order: the only ones served.
    pub live: Vec<Entry>,
    pub coverage: Vec<Range>,
    /// The contiguous range of `coverage` holding the highest head, `None` without runs. Below a gap a delete may
    /// hide in the gap, so older winners are not served.
    pub trusted: Option<Range>,
}

fn assert_one_scope(runs: &[Run]) -> Result<()> {
    for run in runs {
        let violations = validate_run(run);
        if !violations.is_empty() {
            return Err(InvalidIndexInput(format!(
                "invalid run: {}",
                violations.join("; ")
            )));
        }
        if !run.same_scope(&runs[0]) {
            return Err(InvalidIndexInput(
                "runs of different authors, homeservers or groups cannot be combined".into(),
            ));
        }
    }
    Ok(())
}

/// Entries at the same path and cursor are the same event, so they must agree. Each copy is compared with a copy
/// that has a hash once one is seen, so copies with two different hashes are refused whatever the order of the runs.
/// (pubky-app's `merge.ts` compares with the first copy only, which lets a copy without a hash first hide them.)
fn assert_consistent_events(runs: &[Run]) -> Result<()> {
    let mut seen: HashMap<(Cursor, &str), &Entry> = HashMap::new();
    for entry in runs.iter().flat_map(|run| &run.entries) {
        let key = (entry.cursor(), entry.path());
        match seen.get(&key) {
            Some(other) if !same_event(other, entry) => {
                return Err(InvalidIndexInput(format!(
                    "runs disagree about {} at cursor {}",
                    entry.path(),
                    entry.cursor()
                )));
            }
            Some(other) if has_hash(other) || !has_hash(entry) => {}
            _ => {
                seen.insert(key, entry);
            }
        }
    }
    Ok(())
}

fn has_hash(entry: &Entry) -> bool {
    matches!(entry, Entry::Record { hash: Some(_), .. })
}

/// Merges runs of one scope, in any order: per path the entry with the highest cursor wins. Only winners inside the
/// top contiguous range of the coverage are live, because a gap below it may hide a delete of anything older.
pub fn merge_runs(runs: &[Run]) -> Result<MergedRuns> {
    assert_one_scope(runs)?;
    assert_consistent_events(runs)?;

    let mut winners: HashMap<&str, &Entry> = HashMap::new();
    for entry in runs.iter().flat_map(|run| &run.entries) {
        if replaces(winners.get(entry.path()).copied(), entry) {
            winners.insert(entry.path(), entry);
        }
    }
    let mut entries: Vec<Entry> = winners.into_values().cloned().collect();
    entries.sort_by(|a, b| compare_paths(a.path(), b.path()));

    let coverage = coverage_of_runs(runs)?;
    let trusted = coverage.last().copied();
    let live = entries
        .iter()
        .filter(|entry| entry.is_record() && trusted.is_some_and(|t| entry.cursor() > t.tail))
        .cloned()
        .collect();
    Ok(MergedRuns {
        entries,
        live,
        coverage,
        trusted,
    })
}

/// The merge of `runs` as one run per contiguous range of its coverage, tombstones included.
pub fn compact_runs(runs: &[Run]) -> Result<Vec<Run>> {
    let Some(first) = runs.first() else {
        return Ok(Vec::new());
    };
    let merged = merge_runs(runs)?;
    Ok(merged
        .coverage
        .iter()
        .map(|range| Run {
            author: first.author.clone(),
            homeserver: first.homeserver.clone(),
            group: first.group.clone(),
            tail: range.tail,
            head: range.head,
            entries: merged
                .entries
                .iter()
                .filter(|entry| entry.cursor() > range.tail && entry.cursor() <= range.head)
                .cloned()
                .collect(),
        })
        .collect())
}

/// Forgets everything at or below `cutoff`: runs ending there go, runs spanning it start at `cutoff` and lose their
/// older entries. Folding an evicted range again later brings its tombstones back with it.
pub fn evict_below(runs: &[Run], cutoff: Cursor) -> Result<Vec<Run>> {
    assert_one_scope(runs)?;
    Ok(runs
        .iter()
        .filter(|run| run.head > cutoff)
        .map(|run| {
            if run.tail >= cutoff {
                return run.clone();
            }
            Run {
                tail: cutoff,
                entries: run
                    .entries
                    .iter()
                    .filter(|entry| entry.cursor() > cutoff)
                    .cloned()
                    .collect(),
                ..run.clone()
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    //! The cases of pubky-app's `merge.test.ts` and `coverage.test.ts`.
    use super::*;

    fn rec(path: &str, cursor: u64) -> Entry {
        Entry::Record {
            path: path.into(),
            cursor: Cursor(cursor),
            hash: Some(format!("h{cursor}")),
        }
    }

    fn tomb(path: &str, cursor: u64) -> Entry {
        Entry::Tombstone {
            path: path.into(),
            cursor: Cursor(cursor),
        }
    }

    fn range(tail: u64, head: u64) -> Range {
        Range {
            tail: Cursor(tail),
            head: Cursor(head),
        }
    }

    fn run_of(tail: u64, head: u64, entries: Vec<Entry>) -> Run {
        Run {
            author: "alice".into(),
            homeserver: "hs1".into(),
            group: "posts".into(),
            tail: Cursor(tail),
            head: Cursor(head),
            entries,
        }
    }

    /// `path -> kind@cursor` of every winner.
    fn winners(merged: &MergedRuns) -> Vec<String> {
        merged
            .entries
            .iter()
            .map(|e| {
                let kind = if e.is_record() { "record" } else { "tombstone" };
                format!("{}={kind}@{}", e.path(), e.cursor())
            })
            .collect()
    }

    fn live(merged: &MergedRuns) -> Vec<&str> {
        merged.live.iter().map(Entry::path).collect()
    }

    fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
        if items.len() <= 1 {
            return vec![items.to_vec()];
        }
        let mut out = Vec::new();
        for i in 0..items.len() {
            let mut rest = items.to_vec();
            let item = rest.remove(i);
            for mut tail in permutations(&rest) {
                tail.insert(0, item.clone());
                out.push(tail);
            }
        }
        out
    }

    #[test]
    fn merges_no_runs_into_nothing() {
        let merged = merge_runs(&[]).unwrap();
        assert!(merged.entries.is_empty() && merged.live.is_empty() && merged.coverage.is_empty());
        assert_eq!(merged.trusted, None);
    }

    #[test]
    fn refuses_runs_of_different_scopes_and_invalid_runs() {
        for change in [
            |r: &mut Run| r.author = "other".into(),
            |r: &mut Run| r.homeserver = "other".into(),
            |r: &mut Run| r.group = "other".into(),
        ] {
            let mut other = run_of(10, 20, vec![]);
            change(&mut other);
            assert!(merge_runs(&[run_of(0, 10, vec![]), other]).is_err());
        }
        assert!(merge_runs(&[run_of(0, 10, vec![rec("b", 2), rec("a", 3)])]).is_err());
    }

    #[test]
    fn lets_a_later_entry_win() {
        let merged = merge_runs(&[
            run_of(0, 10, vec![rec("a", 4)]),
            run_of(10, 20, vec![rec("a", 15)]),
        ])
        .unwrap();
        assert_eq!(merged.live, vec![rec("a", 15)]);

        let merged = merge_runs(&[
            run_of(0, 10, vec![rec("a", 4), rec("b", 5)]),
            run_of(10, 20, vec![tomb("a", 12)]),
        ])
        .unwrap();
        assert_eq!(live(&merged), ["b"]);
        assert_eq!(winners(&merged), ["a=tombstone@12", "b=record@5"]);
    }

    #[test]
    fn lets_a_tombstone_from_the_stream_start_hide_an_older_record() {
        let merged = merge_runs(&[
            run_of(0, 4, vec![rec("a", 3)]),
            run_of(0, 8, vec![tomb("a", 6)]),
        ])
        .unwrap();
        assert_eq!(winners(&merged), ["a=tombstone@6"]);
        assert!(merged.live.is_empty());
    }

    #[test]
    fn keeps_a_record_nothing_supersedes_and_agrees_over_duplicates() {
        let merged =
            merge_runs(&[run_of(0, 10, vec![rec("a", 4)]), run_of(10, 20, vec![])]).unwrap();
        assert_eq!(live(&merged), ["a"]);

        let a = run_of(0, 10, vec![rec("a", 4), rec("b", 9)]);
        let b = run_of(5, 15, vec![rec("b", 9), rec("c", 12)]);
        let merged = merge_runs(&[a.clone(), b.clone(), a, b]).unwrap();
        assert_eq!(
            winners(&merged),
            ["a=record@4", "b=record@9", "c=record@12"]
        );
    }

    #[test]
    fn serves_only_winners_inside_the_top_contiguous_range() {
        let merged = merge_runs(&[
            run_of(0, 5, vec![rec("a", 2), rec("b", 4)]),
            run_of(8, 12, vec![rec("b", 10), rec("c", 9)]),
        ])
        .unwrap();
        assert_eq!(merged.trusted, Some(range(8, 12)));
        assert_eq!(live(&merged), ["b", "c"]);
        assert_eq!(
            winners(&merged),
            ["a=record@2", "b=record@10", "c=record@9"]
        );
    }

    #[test]
    fn refuses_runs_that_disagree_about_one_event_in_every_order() {
        let runs = [
            run_of(4, 10, vec![rec("a", 5)]),
            run_of(4, 10, vec![tomb("a", 5)]),
            run_of(10, 20, vec![rec("a", 15)]),
        ];
        for order in permutations(&runs) {
            assert!(merge_runs(&order).is_err());
        }
        let other = Entry::Record {
            path: "a".into(),
            cursor: Cursor(5),
            hash: Some("other".into()),
        };
        assert!(
            merge_runs(&[run_of(4, 10, vec![rec("a", 5)]), run_of(4, 10, vec![other])]).is_err()
        );
    }

    #[test]
    fn refuses_two_hashes_of_one_event_behind_a_copy_without_one_in_every_order() {
        let copy = |hash: Option<&str>| {
            run_of(
                4,
                10,
                vec![Entry::Record {
                    path: "a".into(),
                    cursor: Cursor(5),
                    hash: hash.map(Into::into),
                }],
            )
        };
        let runs = [copy(None), copy(Some("h1")), copy(Some("h2"))];
        for order in permutations(&runs) {
            assert!(merge_runs(&order).is_err());
        }
        let agreeing = [copy(None), copy(Some("h1")), copy(Some("h1"))];
        for order in permutations(&agreeing) {
            assert!(merge_runs(&order).is_ok());
        }
    }

    #[test]
    fn matches_a_short_hash_to_the_full_one() {
        let full = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";
        let with = |hash: &str| Entry::Record {
            path: "a".into(),
            cursor: Cursor(5),
            hash: Some(hash.into()),
        };
        let no_hash = Entry::Record {
            path: "a".into(),
            cursor: Cursor(5),
            hash: None,
        };
        assert!(same_event(&with(full), &with(&short_hash(full))));
        assert!(same_event(&with(full), &no_hash));
        assert!(!same_event(&with(full), &tomb("a", 5)));
    }

    #[test]
    fn gives_the_same_result_in_every_order() {
        let runs = [
            run_of(0, 6, vec![rec("a", 2), rec("b", 6)]),
            run_of(4, 12, vec![rec("b", 6), tomb("c", 11), rec("d", 8)]),
            run_of(12, 20, vec![rec("a", 14)]),
            run_of(0, 9, vec![rec("a", 2), rec("b", 6), rec("d", 8)]),
        ];
        let expected = merge_runs(&runs).unwrap();
        assert_eq!(
            winners(&expected),
            ["a=record@14", "b=record@6", "c=tombstone@11", "d=record@8"]
        );
        assert_eq!(live(&expected), ["a", "b", "d"]);
        assert_eq!(expected.trusted, Some(range(0, 20)));
        for order in permutations(&runs) {
            assert_eq!(merge_runs(&order).unwrap(), expected);
        }
    }

    #[test]
    fn reports_the_coverage_gaps_included() {
        let merged = merge_runs(&[
            run_of(0, 5, vec![]),
            run_of(8, 9, vec![]),
            run_of(5, 6, vec![]),
        ])
        .unwrap();
        assert_eq!(merged.coverage, [range(0, 6), range(8, 9)]);
        assert_eq!(merged.trusted, Some(range(8, 9)));
        assert_eq!(gaps(&merged.coverage).unwrap(), [range(6, 8)]);
        assert!(covers(&merged.coverage, Cursor(6)) && !covers(&merged.coverage, Cursor(7)));
        assert!(!covers(&merged.coverage, Cursor(0)) && covers(&merged.coverage, Cursor(9)));
        assert!(normalize_coverage([range(3, 3)]).is_err());
    }

    #[test]
    fn compacts_into_one_run_per_contiguous_range() {
        assert!(compact_runs(&[]).unwrap().is_empty());
        let runs = [
            run_of(0, 10, vec![rec("a", 4), rec("b", 6)]),
            run_of(5, 15, vec![rec("b", 6), rec("c", 12)]),
            run_of(20, 30, vec![tomb("d", 25)]),
        ];
        assert_eq!(
            compact_runs(&runs).unwrap(),
            [
                run_of(0, 15, vec![rec("a", 4), rec("b", 6), rec("c", 12)]),
                run_of(20, 30, vec![tomb("d", 25)]),
            ]
        );
        let deleted = run_of(5, 10, vec![tomb("a", 7)]);
        assert_eq!(
            compact_runs(&[run_of(0, 5, vec![rec("a", 2)]), deleted]).unwrap(),
            [run_of(0, 10, vec![tomb("a", 7)])]
        );
        let runs = [
            run_of(0, 6, vec![rec("a", 6), rec("z", 3)]),
            run_of(6, 12, vec![tomb("z", 9)]),
            run_of(15, 18, vec![]),
        ];
        let compacted = compact_runs(&runs).unwrap();
        assert!(compacted.iter().all(|run| validate_run(run).is_empty()));
        assert_eq!(merge_runs(&compacted).unwrap(), merge_runs(&runs).unwrap());
    }

    #[test]
    fn evicts_below_a_cutoff() {
        let runs = [
            run_of(0, 3, vec![rec("a", 1)]),
            run_of(3, 5, vec![rec("b", 5)]),
            run_of(3, 10, vec![rec("c", 4), rec("d", 8)]),
        ];
        assert_eq!(
            evict_below(&runs, Cursor(5)).unwrap(),
            [run_of(5, 10, vec![rec("d", 8)])]
        );

        let above = run_of(6, 9, vec![rec("a", 7)]);
        let above = [above];
        assert_eq!(evict_below(&above, Cursor(6)).unwrap(), above);
        assert_eq!(evict_below(&above, Cursor(0)).unwrap(), above);

        // a was put at 2 and deleted at 7: folding the evicted range again keeps it deleted.
        let mut evicted = evict_below(&[run_of(0, 10, vec![tomb("a", 7)])], Cursor(4)).unwrap();
        evicted.push(run_of(0, 4, vec![rec("a", 2)]));
        assert!(merge_runs(&evicted).unwrap().live.is_empty());

        let mut other = run_of(5, 9, vec![]);
        other.author = "bob".into();
        assert!(evict_below(&[run_of(0, 5, vec![]), other], Cursor(1)).is_err());
    }
}
