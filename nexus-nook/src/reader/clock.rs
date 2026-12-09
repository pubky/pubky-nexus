//! A homeserver's clock, as pubky-app's crawler keeps one (`timeTable.ts`): where in the homeserver's log the window
//! starts, from the dates the writes read there claim.
//!
//! A write cannot happen before the time its path claims, on an honest clock, and cursors grow with time, so the log at
//! a cursor is at least as late as the latest date at or below it. A date says nothing the other way: a copy, an edit
//! or a backdated id carries an old date at a new cursor. So the clock keeps the lower envelope of the dates, by cursor
//! each one later than every one below it, and the window starts at the last cursor of it dated before the window's
//! start. A burst of old dates can neither raise nor lower it.

use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};

/// How far past the reader's clock a date still counts (µs): one further ahead was claimed by a clock running ahead.
pub const CLOCK_SKEW_MICROS: i64 = 5 * 60 * 1_000_000;

/// The lower envelope of a homeserver's write dates: per cursor its date (µs), the dates growing with the cursors.
#[derive(Debug, Default, Clone)]
pub struct Clock {
    envelope: BTreeMap<u64, i64>,
}

impl Clock {
    /// Adds a write at `cursor` its path dates at `micros`, read at `now` (µs). A date ahead of `now`, past the skew,
    /// stays out for good, so it never counts once its time has passed.
    pub fn add(&mut self, cursor: u64, micros: i64, now: i64) {
        if micros > now.saturating_add(CLOCK_SKEW_MICROS) {
            return;
        }
        let dominated = self
            .envelope
            .range(..=cursor)
            .next_back()
            .is_some_and(|(_, &below)| below >= micros);
        if dominated {
            return;
        }
        self.envelope.insert(cursor, micros);
        let above: Vec<u64> = self
            .envelope
            .range((Excluded(cursor), Unbounded))
            .take_while(|(_, &date)| date <= micros)
            .map(|(&above, _)| above)
            .collect();
        for above in above {
            self.envelope.remove(&above);
        }
    }

    /// Whether it knows no date yet.
    pub fn is_empty(&self) -> bool {
        self.envelope.is_empty()
    }

    /// The cursor the clock places at `start` (µs): the last one dated before it, `None` while the window may start
    /// below everything the clock knows.
    pub fn cutoff(&self, start: i64) -> Option<u64> {
        self.envelope
            .iter()
            .take_while(|(_, &date)| date < start)
            .last()
            .map(|(&cursor, _)| cursor)
    }

    /// Forgets what no later window can start on: below `start`, all but the last date. Starts only move on, and a date
    /// added later below the one kept either changes nothing or takes its place.
    pub fn prune(&mut self, start: i64) {
        if let Some(cutoff) = self.cutoff(start) {
            self.envelope = self.envelope.split_off(&cutoff);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000_000;

    fn clock(samples: &[(u64, i64)]) -> Clock {
        let mut clock = Clock::default();
        for &(cursor, micros) in samples {
            clock.add(cursor, micros, NOW);
        }
        clock
    }

    #[test]
    fn the_window_starts_at_the_last_cursor_dated_before_it() {
        let clock = clock(&[(10, 100), (20, 200), (30, 300)]);
        assert_eq!(clock.cutoff(250), Some(20));
        assert_eq!(clock.cutoff(300), Some(20));
        assert_eq!(clock.cutoff(100), None);
        assert_eq!(clock.cutoff(1_000), Some(30));
    }

    #[test]
    fn old_dates_written_late_move_nothing() {
        // A copy of old posts at 40-60, dated before everything: the window still starts at 20.
        let clock = clock(&[
            (10, 100),
            (20, 200),
            (30, 300),
            (40, 50),
            (50, 60),
            (60, 70),
        ]);
        assert_eq!(clock.cutoff(250), Some(20));
        assert_eq!(clock.cutoff(60), None);
    }

    #[test]
    fn a_later_date_below_lowers_the_start() {
        // Read in any order: a write at 15 dated 260 proves the log is past 250 from 15 on.
        let mut clock = clock(&[(10, 100), (20, 200), (30, 300)]);
        assert_eq!(clock.cutoff(250), Some(20));
        clock.add(15, 260, NOW);
        assert_eq!(clock.cutoff(250), Some(10));
    }

    #[test]
    fn a_date_ahead_of_now_does_not_count() {
        let clock = clock(&[(10, 100), (20, NOW + CLOCK_SKEW_MICROS + 1), (30, 300)]);
        assert_eq!(clock.cutoff(250), Some(10));
    }

    #[test]
    fn pruning_keeps_every_later_start() {
        let mut clock = clock(&[(10, 100), (20, 200), (30, 300), (40, 400)]);
        clock.prune(250);
        assert_eq!(clock.cutoff(250), Some(20));
        assert_eq!(clock.cutoff(350), Some(30));
        assert_eq!(clock.envelope.len(), 3);
        clock.add(5, 150, NOW);
        assert_eq!(clock.cutoff(250), Some(20));
        // As without pruning: a write at 5 dated past 250 leaves nothing known dated before it.
        clock.add(5, 260, NOW);
        assert_eq!(clock.cutoff(250), None);
    }
}
