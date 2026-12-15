use std::time::Duration;

use nexus_common::WatcherConfig;

use crate::errors::EventProcessorError;
use crate::service::indexer::ReadOutcome;

/// The waits between a user's reads, see [`PollSchedule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollTiming {
    /// Wait after a read that found events, and the first wait of a user with none.
    /// See [WatcherConfig::user_poll_interval_ms]
    pub poll_interval: Duration,
    /// Longest wait between the reads of a user with no new events.
    /// See [WatcherConfig::user_idle_poll_interval_ms]
    pub idle_poll_interval: Duration,
    /// First wait after a read the homeserver or the user failed.
    /// See [WatcherConfig::initial_backoff_secs]
    pub initial_backoff: Duration,
    /// Longest wait after a failed read. See [WatcherConfig::max_backoff_secs]
    pub max_backoff: Duration,
}

impl PollTiming {
    pub fn from_config(config: &WatcherConfig) -> Self {
        Self {
            poll_interval: Duration::from_millis(config.user_poll_interval_ms),
            idle_poll_interval: Duration::from_millis(config.user_idle_poll_interval_ms),
            initial_backoff: Duration::from_secs(config.initial_backoff_secs),
            max_backoff: Duration::from_secs(config.max_backoff_secs),
        }
    }
}

/// When one user is read next, from how their reads have gone.
///
/// - A read that filled its limit is followed at once: more events are waiting.
/// - A read that found events is followed after the poll interval.
/// - A read that found none doubles the wait, from the poll interval up to the idle
///   interval, so a quiet user costs their homeserver few requests. Any event resets it.
/// - A failed read doubles the wait up to the max backoff. It starts from the poll interval
///   when the failure was ours ([`EventProcessorError::is_ours`]), and from the initial
///   backoff when it was the homeserver's or the user's. Any read that succeeds resets it.
/// - A read the homeserver rate limited with a `Retry-After` waits what it asked for, up to
///   the max backoff, in place of that backoff, and is not counted as a failure by it. It
///   waits no less than a read that found nothing would have: a refusal does not bring a
///   quiet user's next read forward.
///
/// No wait after a read that found nothing or failed is below the poll interval, whatever
/// the idle interval and the backoffs are set to, so such a user is never read in a tight loop.
#[derive(Debug)]
pub struct PollSchedule {
    timing: PollTiming,
    /// Wait after the next read that finds no events
    idle_wait: Duration,
    /// Reads that have failed in a row
    failures: u32,
}

impl PollSchedule {
    pub fn new(timing: PollTiming) -> Self {
        Self {
            timing,
            idle_wait: timing.poll_interval,
            failures: 0,
        }
    }

    /// The wait before the next read, after one that ended with `result`.
    pub fn wait_after(&mut self, result: &Result<ReadOutcome, EventProcessorError>) -> Duration {
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => return self.backoff(error),
        };
        self.failures = 0;

        match outcome {
            ReadOutcome::Idle => {
                let wait = self.idle_wait;
                self.idle_wait = wait
                    .saturating_mul(2)
                    .min(self.timing.idle_poll_interval)
                    .max(self.timing.poll_interval);
                wait
            }
            ReadOutcome::CaughtUp => {
                self.idle_wait = self.timing.poll_interval;
                self.timing.poll_interval
            }
            ReadOutcome::More => {
                self.idle_wait = self.timing.poll_interval;
                Duration::ZERO
            }
        }
    }

    fn backoff(&mut self, error: &EventProcessorError) -> Duration {
        // The homeserver said when to come back, which is better than a guess that doubles.
        // The idle wait, never below the poll interval, is the floor: refusing a quiet user
        // must not have them ask sooner than answering them would have.
        if let Some(retry_after) = error.retry_after() {
            return retry_after.min(self.timing.max_backoff).max(self.idle_wait);
        }
        let first = if error.is_ours() {
            self.timing.poll_interval
        } else {
            self.timing.initial_backoff
        };
        let doublings = 1u32.checked_shl(self.failures).unwrap_or(u32::MAX);
        self.failures = self.failures.saturating_add(1);
        first
            .saturating_mul(doublings)
            .min(self.timing.max_backoff)
            .max(self.timing.poll_interval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timing() -> PollTiming {
        PollTiming {
            poll_interval: Duration::from_secs(5),
            idle_poll_interval: Duration::from_secs(300),
            initial_backoff: Duration::from_secs(60),
            max_backoff: Duration::from_secs(3_600),
        }
    }

    fn secs(schedule: &mut PollSchedule, result: Result<ReadOutcome, EventProcessorError>) -> u64 {
        schedule.wait_after(&result).as_secs()
    }

    /// A failure of the homeserver: its event stream answered a 5xx.
    fn homeserver_failure() -> Result<ReadOutcome, EventProcessorError> {
        Err(EventProcessorError::HsEventsStreamServerError("503".into()))
    }

    /// A failure of ours: a graph query failed.
    fn our_failure() -> Result<ReadOutcome, EventProcessorError> {
        Err(EventProcessorError::GraphQueryFailed(
            true,
            "deadlock".into(),
        ))
    }

    /// The homeserver rate limited the user's event stream, and asked for `retry_after`
    /// seconds, if any.
    fn rate_limited(retry_after: Option<u64>) -> Result<ReadOutcome, EventProcessorError> {
        Err(EventProcessorError::HsEventsStreamRateLimited {
            retry_after: retry_after.map(Duration::from_secs),
        })
    }

    /// A rate-limited read waits what the homeserver asked for, each time: the wait does
    /// not double, however often the homeserver says it again.
    #[test]
    fn a_rate_limited_read_waits_what_the_homeserver_asked_for() {
        let mut schedule = PollSchedule::new(timing());

        let waits: Vec<u64> = (0..4)
            .map(|_| secs(&mut schedule, rate_limited(Some(30))))
            .collect();

        assert_eq!(waits, [30, 30, 30, 30]);
    }

    /// A homeserver that asks for less than the poll interval is asked again after one poll
    /// interval, and one that asks for more than the max backoff after the max backoff.
    #[test]
    fn a_retry_after_stays_between_the_poll_interval_and_the_max_backoff() {
        let mut schedule = PollSchedule::new(timing());

        assert_eq!(secs(&mut schedule, rate_limited(Some(1))), 5);
        assert_eq!(secs(&mut schedule, rate_limited(Some(0))), 5);
        assert_eq!(secs(&mut schedule, rate_limited(Some(86_400))), 3_600);
    }

    /// A quiet user who is refused is not read sooner than if they had been answered: they
    /// wait their idle wait when the homeserver asks for less, and that idle wait is left
    /// as it was.
    #[test]
    fn a_refused_quiet_user_waits_their_idle_wait_at_least() {
        let mut schedule = PollSchedule::new(timing());
        let idle_waits: Vec<u64> = (0..3)
            .map(|_| secs(&mut schedule, Ok(ReadOutcome::Idle)))
            .collect();
        assert_eq!(idle_waits, [5, 10, 20]);

        assert_eq!(secs(&mut schedule, rate_limited(Some(1))), 40);
        assert_eq!(secs(&mut schedule, rate_limited(Some(90))), 90);
        assert_eq!(secs(&mut schedule, Ok(ReadOutcome::Idle)), 40);
    }

    /// The idle wait is the floor above a lower max backoff too: a quiet user waits it
    /// whether the homeserver asks for less than it or for more than the max.
    #[test]
    fn a_refused_quiet_user_waits_their_idle_wait_above_a_lower_max_backoff() {
        let mut schedule = PollSchedule::new(PollTiming {
            max_backoff: Duration::from_secs(30),
            ..timing()
        });
        for _ in 0..3 {
            schedule.wait_after(&Ok(ReadOutcome::Idle));
        }

        assert_eq!(secs(&mut schedule, rate_limited(Some(1))), 40);
        assert_eq!(secs(&mut schedule, rate_limited(Some(90))), 40);
    }

    /// A user who has events is asked again after the poll interval when the homeserver
    /// asks for less, however quiet they were before.
    #[test]
    fn a_refused_user_with_events_waits_the_poll_interval() {
        let mut schedule = PollSchedule::new(timing());
        for _ in 0..3 {
            schedule.wait_after(&Ok(ReadOutcome::Idle));
        }
        schedule.wait_after(&Ok(ReadOutcome::CaughtUp));

        assert_eq!(secs(&mut schedule, rate_limited(Some(1))), 5);
    }

    /// A rate limit that names no wait backs off like any failure of the homeserver.
    #[test]
    fn a_rate_limit_without_a_retry_after_backs_off() {
        let mut schedule = PollSchedule::new(timing());

        let waits: Vec<u64> = (0..3)
            .map(|_| secs(&mut schedule, rate_limited(None)))
            .collect();

        assert_eq!(waits, [60, 120, 240]);
    }

    /// A wait the homeserver asked for is no step of the backoff: the failures around it
    /// double as if it had not happened.
    #[test]
    fn a_retry_after_is_not_counted_by_the_backoff() {
        let mut schedule = PollSchedule::new(timing());

        assert_eq!(secs(&mut schedule, homeserver_failure()), 60);
        assert_eq!(secs(&mut schedule, rate_limited(Some(30))), 30);
        assert_eq!(secs(&mut schedule, homeserver_failure()), 120);
    }

    /// A quiet user is read less and less often, down to once per idle interval.
    #[test]
    fn idle_reads_double_the_wait_up_to_the_idle_interval() {
        let mut schedule = PollSchedule::new(timing());

        let waits: Vec<u64> = (0..9)
            .map(|_| secs(&mut schedule, Ok(ReadOutcome::Idle)))
            .collect();

        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300, 300]);
    }

    /// New events bring a quiet user back to the poll interval, and the idle wait starts over.
    #[test]
    fn events_reset_the_idle_wait() {
        for (outcome, wait) in [(ReadOutcome::CaughtUp, 5), (ReadOutcome::More, 0)] {
            let mut schedule = PollSchedule::new(timing());
            for _ in 0..4 {
                schedule.wait_after(&Ok(ReadOutcome::Idle));
            }

            assert_eq!(secs(&mut schedule, Ok(outcome)), wait, "{outcome:?}");
            assert_eq!(secs(&mut schedule, Ok(ReadOutcome::Idle)), 5, "{outcome:?}");
            assert_eq!(
                secs(&mut schedule, Ok(ReadOutcome::Idle)),
                10,
                "{outcome:?}"
            );
        }
    }

    /// An idle interval set below the poll interval does not make a quiet user read more
    /// often than a busy one.
    #[test]
    fn idle_wait_is_never_below_the_poll_interval() {
        let mut schedule = PollSchedule::new(PollTiming {
            idle_poll_interval: Duration::from_secs(1),
            ..timing()
        });

        let waits: Vec<u64> = (0..3)
            .map(|_| secs(&mut schedule, Ok(ReadOutcome::Idle)))
            .collect();

        assert_eq!(waits, [5, 5, 5]);
    }

    /// A homeserver that keeps failing a user's read is asked less and less often.
    #[test]
    fn homeserver_failures_back_off_from_the_initial_backoff() {
        let mut schedule = PollSchedule::new(timing());

        let waits: Vec<u64> = (0..8)
            .map(|_| secs(&mut schedule, homeserver_failure()))
            .collect();

        assert_eq!(waits, [60, 120, 240, 480, 960, 1_920, 3_600, 3_600]);
    }

    /// A failure of ours is tried again soon, and still backs off while it lasts, so a
    /// database outage does not have every user's homeserver asked every poll interval.
    #[test]
    fn our_failures_back_off_from_the_poll_interval() {
        let mut schedule = PollSchedule::new(timing());

        let waits: Vec<u64> = (0..4).map(|_| secs(&mut schedule, our_failure())).collect();

        assert_eq!(waits, [5, 10, 20, 40]);
    }

    /// One read that succeeds ends the backoff: the next failure starts it over.
    #[test]
    fn a_read_that_succeeds_resets_the_backoff() {
        for outcome in [ReadOutcome::Idle, ReadOutcome::CaughtUp, ReadOutcome::More] {
            let mut schedule = PollSchedule::new(timing());
            for _ in 0..3 {
                schedule.wait_after(&homeserver_failure());
            }

            schedule.wait_after(&Ok(outcome));

            assert_eq!(secs(&mut schedule, homeserver_failure()), 60, "{outcome:?}");
        }
    }

    /// A failed read tells nothing about whether the user has new events, so it leaves the
    /// idle wait where it was.
    #[test]
    fn a_failed_read_keeps_the_idle_wait() {
        let mut schedule = PollSchedule::new(timing());
        for _ in 0..2 {
            schedule.wait_after(&Ok(ReadOutcome::Idle));
        }

        schedule.wait_after(&homeserver_failure());

        assert_eq!(secs(&mut schedule, Ok(ReadOutcome::Idle)), 20);
    }

    /// Backoffs set to zero, or a max below the poll interval, do not have a user whose reads
    /// fail read in a tight loop: the wait is the poll interval at least, also when the
    /// homeserver asked for a wait that the max cuts down.
    #[test]
    fn a_failed_read_waits_the_poll_interval_at_least() {
        let zero_backoffs = PollTiming {
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
            ..timing()
        };
        let max_below_the_poll_interval = PollTiming {
            max_backoff: Duration::from_secs(1),
            ..timing()
        };
        let failures: [fn() -> Result<ReadOutcome, EventProcessorError>; 3] =
            [homeserver_failure, our_failure, || rate_limited(Some(30))];
        for timing in [zero_backoffs, max_below_the_poll_interval] {
            for failure in failures {
                let mut schedule = PollSchedule::new(timing);

                let waits: Vec<u64> = (0..3).map(|_| secs(&mut schedule, failure())).collect();

                assert_eq!(waits, [5, 5, 5], "{timing:?}");
            }
        }
    }

    /// An initial backoff above the max waits the max from the first failure on.
    #[test]
    fn an_initial_backoff_above_the_max_waits_the_max() {
        let mut schedule = PollSchedule::new(PollTiming {
            initial_backoff: Duration::from_secs(7_200),
            ..timing()
        });

        assert_eq!(secs(&mut schedule, homeserver_failure()), 3_600);
    }

    /// A read that has failed more times than a wait can double still waits the max backoff.
    #[test]
    fn backoff_holds_at_the_max_however_long_the_failures_last() {
        let mut schedule = PollSchedule::new(timing());

        let last = (0..100)
            .map(|_| secs(&mut schedule, homeserver_failure()))
            .last();

        assert_eq!(last, Some(3_600));
    }
}
