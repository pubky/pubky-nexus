//! The [`Cycle`]: one round over the Homeservers an Indexer follows.
//!
//! Use a [`Cycle`] when one Indexer follows many Homeservers with its own [`Run`]: each Cycle
//! lists them and gives each its Turn, one after the other. A Homeserver in backoff is
//! skipped; for any other, the Cycle builds its [`Run`] and runs it. How each Turn ended is
//! reported in [`CycleStats`].
//!
//! A Consumer ([`Watcher`](crate::Watcher)) does not run under a Cycle: an Indexer that
//! follows many Homeservers with Consumers calls one per Homeserver, in its own loop.

use std::fmt::{Debug, Display};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pubky::PublicKey;
use tokio::sync::watch::Receiver;
use tracing::{debug, error, info};

use crate::run::{Run, RunError};

/// How one Homeserver's Turn in a Cycle ended: how its Run went, or why it had none.
/// Recorded in [`Turn::status`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TurnStatus {
    /// [`Cycle::build_run`] failed, so the Homeserver had no Run.
    FailedToBuild,
    /// The Run completed ([`turn_status_from_run`] of `Ok`).
    Ok,
    /// The Run failed ([`RunError::Internal`]).
    Error,
    /// The Run panicked ([`RunError::Panicked`]).
    Panic,
    /// The Run reached its Budget ([`RunError::BudgetSpent`]).
    BudgetSpent,
    /// [`Cycle::should_skip`] skipped the Homeserver, so it had no Run.
    Skipped,
}

/// A Turn: one Homeserver's place in a Cycle, its Run or the reason it had none.
/// Collected in [`CycleStats`].
#[derive(Debug)]
#[non_exhaustive]
pub struct Turn {
    /// The Homeserver pubkey, as [`Cycle::homeservers`] listed it.
    pub hs_pubkey: PublicKey,
    /// How long building and running its Run took; zero when it was skipped.
    /// Measured by [`Cycle::run`].
    pub duration: Duration,
    /// How the Turn ended.
    pub status: TurnStatus,
}

/// Every Homeserver's Turn in a Cycle, in order.
/// Handed to [`Cycle::after_cycle`].
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct CycleStats {
    /// One [`Turn`] per Homeserver, in the order they were taken.
    pub turns: Vec<Turn>,
}

impl CycleStats {
    /// Records the Turn of `hs_pubkey`, which took `duration` and ended with `status`.
    pub fn add_turn(&mut self, hs_pubkey: PublicKey, duration: Duration, status: TurnStatus) {
        let turn = Turn {
            hs_pubkey,
            duration,
            status,
        };
        self.turns.push(turn);
    }

    fn count(&self, status: TurnStatus) -> usize {
        self.turns
            .iter()
            .filter(|turn| turn.status == status)
            .count()
    }

    /// Number of Homeservers whose Run completed ([`TurnStatus::Ok`]).
    pub fn count_ok(&self) -> usize {
        self.count(TurnStatus::Ok)
    }

    /// Number of Homeservers whose Run failed with an error ([`TurnStatus::Error`]).
    pub fn count_error(&self) -> usize {
        self.count(TurnStatus::Error)
    }

    /// Number of Homeservers whose Run panicked ([`TurnStatus::Panic`]).
    pub fn count_panic(&self) -> usize {
        self.count(TurnStatus::Panic)
    }

    /// Number of Homeservers whose Run reached its Budget
    /// ([`TurnStatus::BudgetSpent`]).
    pub fn count_budget_spent(&self) -> usize {
        self.count(TurnStatus::BudgetSpent)
    }

    /// Number of Homeservers whose Run could not be built
    /// ([`TurnStatus::FailedToBuild`]).
    pub fn count_failed_to_build(&self) -> usize {
        self.count(TurnStatus::FailedToBuild)
    }

    /// Number of Homeservers skipped, e.g. because they were in backoff
    /// ([`TurnStatus::Skipped`]).
    pub fn count_skipped(&self) -> usize {
        self.count(TurnStatus::Skipped)
    }
}

/// A Cycle's [`CycleStats`] once [`Cycle::after_cycle`] has been through them.
/// [`Cycle::run`] returns it.
#[derive(Debug)]
pub struct CycleReport(CycleStats);

impl CycleReport {
    /// The report of a Cycle whose Turns are `stats`.
    /// Built by an implementation of [`Cycle::after_cycle`].
    pub fn new(stats: CycleStats) -> Self {
        Self(stats)
    }

    /// The [`CycleStats`] the report holds.
    pub fn into_stats(self) -> CycleStats {
        self.0
    }
}

/// The [`TurnStatus`] a Run that ended with `result` is recorded with.
pub fn turn_status_from_run<Err>(result: Result<(), RunError<Err>>) -> TurnStatus {
    match result {
        Ok(_) => TurnStatus::Ok,
        Err(RunError::Internal(_)) => TurnStatus::Error,
        Err(RunError::Panicked) => TurnStatus::Panic,
        Err(RunError::BudgetSpent) => TurnStatus::BudgetSpent,
    }
}

/// A Cycle: one round over the Homeservers an Indexer follows, one Turn each, one after the
/// other, so that Runs never overlap.
///
/// Generic over the Runs' Event `E` and error type `Err`. Which Homeservers get a Turn,
/// in what order, how many Runs a Cycle makes and which Homeservers are skipped are hooks:
/// [`Self::homeservers`], [`Self::run_limit`] and [`Self::should_skip`].
#[async_trait::async_trait]
pub trait Cycle<E, Err>: Send + Sync
where
    E: Send + Sync + 'static,
    Err: Display + Debug + Send + Sync + 'static,
{
    /// Why this Cycle could not list its Homeservers ([`Self::homeservers`]) or build a
    /// Run ([`Self::build_run`]). These are the implementor's own lookups, so the
    /// implementor picks the type.
    type Error: Display + Debug + Send + Sync + 'static;

    /// The shutdown signal: once it is `true`, [`Self::run`] stops before the next Turn.
    fn shutdown_rx(&self) -> Receiver<bool>;

    /// Builds the [`Run`] of the Homeserver `hs_pubkey`'s Turn, ready to be run.
    async fn build_run(&self, hs_pubkey: &PublicKey) -> Result<Arc<dyn Run<E, Err>>, Self::Error>;

    /// The Homeservers this Cycle goes round, as Homeserver pubkeys, ordered by priority.
    /// Called once, at the start of [`Self::run`].
    ///
    /// An Indexer that keeps its Homeservers as text parses them here (the crate docs name
    /// the SDK's parsers and the forms each reads).
    ///
    /// The list is not truncated here: [`Self::run_limit`] is applied in [`Self::run`], after
    /// the Homeservers [`Self::should_skip`] names are skipped.
    ///
    /// # Errors
    /// An `Err` ends [`Self::run`] before any Turn, and [`Self::after_cycle`] is not called,
    /// so a value that does not parse is better dropped and logged than returned as an `Err`.
    async fn homeservers(&self) -> Result<Vec<PublicKey>, Self::Error>;

    /// Maximum number of Homeservers whose Run is built and run per Cycle. Homeservers
    /// skipped by [`Self::should_skip`] don't count.
    ///
    /// No limit by default.
    fn run_limit(&self) -> usize {
        usize::MAX
    }

    /// What the Cycle does with its [`CycleStats`], at the end of [`Self::run`]: log them,
    /// record metrics.
    ///
    /// Does nothing by default.
    async fn after_cycle(&self, stats: CycleStats) -> CycleReport {
        CycleReport::new(stats)
    }

    /// One Cycle: gives each Homeserver its Turn, building and running its Run, until
    /// [`Self::run_limit`] Runs are made or shutdown is signalled. A Homeserver
    /// [`Self::should_skip`] names gets a Turn without a Run.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future aborts the task of the Turn's Run in progress, and its
    /// Checkpoints are lost: see [`run_on_own_task`](crate::run::run_on_own_task#cancel-safety).
    /// Neither [`Self::record_turn`] for that Turn nor [`Self::after_cycle`] is called, so a
    /// backoff they keep is not updated. To end a Cycle and have both called, use
    /// [`Self::shutdown_rx`].
    ///
    /// # Panics
    ///
    /// Outside a Tokio runtime with its time driver: see
    /// [`run_on_own_task`](crate::run::run_on_own_task#panics).
    async fn run(&self) -> Result<CycleReport, Self::Error> {
        let hs_pubkeys = self.homeservers().await?;
        let run_limit = self.run_limit();
        let mut runs = 0;
        let mut cycle_stats = CycleStats::default();

        for hs_pubkey in hs_pubkeys {
            if runs >= run_limit {
                break;
            }

            if *self.shutdown_rx().borrow() {
                info!(homeserver = %hs_pubkey.as_inner(), "Shutdown detected; exiting run loop");
                break;
            }

            if self.should_skip(&hs_pubkey).await {
                debug!(homeserver = %hs_pubkey.as_inner(), "Skipping homeserver in backoff");
                cycle_stats.add_turn(hs_pubkey, Duration::ZERO, TurnStatus::Skipped);
                continue;
            }

            runs += 1;
            let t0 = Instant::now();
            let status = match self.build_run(&hs_pubkey).await {
                Ok(run) => turn_status_from_run(run.run().await),
                Err(e) => {
                    error!(
                        homeserver = %hs_pubkey.as_inner(),
                        error = %e,
                        "Failed to build the Run"
                    );
                    TurnStatus::FailedToBuild
                }
            };
            let duration = t0.elapsed();

            self.record_turn(&hs_pubkey, &status).await;
            cycle_stats.add_turn(hs_pubkey, duration, status);
        }

        let report = self.after_cycle(cycle_stats).await;
        Ok(report)
    }

    /// Whether the Homeserver `hs_pubkey` has no Run this Cycle, e.g. because it is in
    /// backoff. Called before its Run is built. A skipped Homeserver does not count against
    /// [`Self::run_limit`].
    ///
    /// Skips none by default.
    async fn should_skip(&self, _hs_pubkey: &PublicKey) -> bool {
        false
    }

    /// Called by [`Self::run`] after a Homeserver's Turn (build + run), with its
    /// [`TurnStatus`], to update the backoff that [`Self::should_skip`] checks.
    ///
    /// Does nothing by default.
    async fn record_turn(&self, _hs_pubkey: &PublicKey, _status: &TurnStatus) {}
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use pubky::PublicKey;
    use tokio::sync::watch::{self, Receiver};

    use super::{Cycle, TurnStatus};
    use crate::fixtures::key;
    use crate::run::{Run, RunOutcome};

    /// How a Homeserver's Turn goes in the test's Cycle.
    #[derive(Clone, Copy)]
    enum Script {
        Completes,
        Fails,
        Panics,
        SpendsItsBudget,
        CannotBeBuilt,
        /// Completes, having signalled shutdown to the Cycle.
        SignalsShutdown,
    }

    /// A Run that ends as its `script` says.
    struct ScriptedRun {
        hs_pubkey: PublicKey,
        script: Script,
        shutdown_tx: watch::Sender<bool>,
    }

    #[async_trait::async_trait]
    impl Run<(), &'static str> for ScriptedRun {
        fn instance_name(&self) -> &'static str {
            "ScriptedRun"
        }

        fn hs_pubkey(&self) -> &PublicKey {
            &self.hs_pubkey
        }

        async fn run_internal(self: Arc<Self>) -> Result<RunOutcome, &'static str> {
            match self.script {
                Script::Completes => Ok(RunOutcome::Completed),
                Script::CannotBeBuilt => unreachable!("its Run is never built"),
                Script::Fails => Err("the run failed"),
                Script::Panics => panic!("the run panicked"),
                Script::SpendsItsBudget => Ok(RunOutcome::BudgetSpent),
                Script::SignalsShutdown => {
                    self.shutdown_tx.send_replace(true);
                    Ok(RunOutcome::Completed)
                }
            }
        }

        async fn handle(&self, _event: &()) -> Result<(), &'static str> {
            Ok(())
        }
    }

    /// A Cycle over the Homeservers of `turns`, in that order, each with the script of its
    /// Turn. It skips the Homeservers in `skipped`, makes `run_limit` Runs at most, and
    /// records what `record_turn` is given.
    struct Scripted {
        turns: Vec<(PublicKey, Script)>,
        skipped: Vec<PublicKey>,
        run_limit: usize,
        shutdown_tx: watch::Sender<bool>,
        recorded: Mutex<Vec<(PublicKey, TurnStatus)>>,
    }

    impl Scripted {
        fn new(turns: Vec<(PublicKey, Script)>) -> Self {
            Self {
                turns,
                skipped: Vec::new(),
                run_limit: usize::MAX,
                shutdown_tx: watch::channel(false).0,
                recorded: Mutex::default(),
            }
        }

        /// Runs the Cycle, and returns each Turn's Homeserver and status, in order.
        async fn turns(&self) -> Vec<(PublicKey, TurnStatus)> {
            let stats = self.run().await.unwrap().into_stats();
            stats
                .turns
                .into_iter()
                .map(|turn| (turn.hs_pubkey, turn.status))
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl Cycle<(), &'static str> for Scripted {
        type Error = &'static str;

        fn shutdown_rx(&self) -> Receiver<bool> {
            self.shutdown_tx.subscribe()
        }

        async fn build_run(
            &self,
            hs_pubkey: &PublicKey,
        ) -> Result<Arc<dyn Run<(), &'static str>>, Self::Error> {
            let (_, script) = self
                .turns
                .iter()
                .find(|(turn, _)| turn == hs_pubkey)
                .expect("a Homeserver the Cycle listed");
            if matches!(script, Script::CannotBeBuilt) {
                return Err("no run for this homeserver");
            }
            Ok(Arc::new(ScriptedRun {
                hs_pubkey: hs_pubkey.clone(),
                script: *script,
                shutdown_tx: self.shutdown_tx.clone(),
            }))
        }

        async fn homeservers(&self) -> Result<Vec<PublicKey>, Self::Error> {
            Ok(self.turns.iter().map(|(turn, _)| turn.clone()).collect())
        }

        fn run_limit(&self) -> usize {
            self.run_limit
        }

        async fn should_skip(&self, hs_pubkey: &PublicKey) -> bool {
            self.skipped.contains(hs_pubkey)
        }

        async fn record_turn(&self, hs_pubkey: &PublicKey, status: &TurnStatus) {
            let turn = (hs_pubkey.clone(), status.clone());
            self.recorded.lock().unwrap().push(turn);
        }
    }

    /// Each Homeserver gets its Turn, in order, recorded with how its Run ended or that it
    /// could not be built, and `record_turn` is given the same. A Run that fails or panics
    /// does not end the Cycle.
    #[tokio::test]
    async fn each_homeserver_gets_a_turn_recorded_with_how_its_run_ended() {
        let scripts = [
            (Script::Fails, TurnStatus::Error),
            (Script::Panics, TurnStatus::Panic),
            (Script::SpendsItsBudget, TurnStatus::BudgetSpent),
            (Script::CannotBeBuilt, TurnStatus::FailedToBuild),
            (Script::Completes, TurnStatus::Ok),
        ];
        let homeservers: Vec<PublicKey> = scripts.iter().map(|_| key()).collect();
        let expected: Vec<_> = homeservers
            .iter()
            .cloned()
            .zip(scripts.iter().map(|(_, status)| status.clone()))
            .collect();
        let cycle = Scripted::new(
            homeservers
                .into_iter()
                .zip(scripts.iter().map(|(script, _)| *script))
                .collect(),
        );

        let stats = cycle.run().await.unwrap().into_stats();

        let turns: Vec<_> = stats
            .turns
            .iter()
            .map(|turn| (turn.hs_pubkey.clone(), turn.status.clone()))
            .collect();
        assert_eq!(turns, expected);
        assert_eq!(*cycle.recorded.lock().unwrap(), expected);
        assert_eq!(
            (
                stats.count_error(),
                stats.count_panic(),
                stats.count_budget_spent(),
                stats.count_failed_to_build(),
                stats.count_ok(),
                stats.count_skipped(),
            ),
            (1, 1, 1, 1, 1, 0)
        );
    }

    /// A Homeserver the Cycle skips gets a Turn without a Run, which does not count against
    /// the run limit and is not given to `record_turn`. Once the limit is reached, the
    /// Homeservers left get no Turn.
    #[tokio::test]
    async fn a_skipped_homeserver_has_no_run_and_does_not_count_against_the_run_limit() {
        let (first, second, third) = (key(), key(), key());
        let cycle = Scripted {
            skipped: vec![first.clone()],
            run_limit: 1,
            ..Scripted::new(vec![
                (first.clone(), Script::Panics),
                (second.clone(), Script::Completes),
                (third, Script::Panics),
            ])
        };

        let turns = cycle.turns().await;

        assert_eq!(
            turns,
            [
                (first, TurnStatus::Skipped),
                (second.clone(), TurnStatus::Ok)
            ]
        );
        assert_eq!(*cycle.recorded.lock().unwrap(), [(second, TurnStatus::Ok)]);
    }

    /// Once shutdown is signalled, the Cycle stops before the next Turn: the Run in
    /// progress ends and is recorded, and the Homeservers left get no Turn.
    #[tokio::test]
    async fn a_cycle_stops_before_the_next_turn_once_shutdown_is_signalled() {
        let (first, second) = (key(), key());
        let cycle = Scripted::new(vec![
            (first.clone(), Script::SignalsShutdown),
            (second, Script::Panics),
        ]);

        let turns = cycle.turns().await;

        assert_eq!(turns, [(first, TurnStatus::Ok)]);
    }
}
