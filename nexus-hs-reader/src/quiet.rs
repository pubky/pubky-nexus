use std::collections::{HashMap, HashSet};

use pubky::PublicKey;
use tokio::sync::Mutex;

/// Upper bound on how many consecutive runs a quiet user is skipped: one read in this many.
const MAX_SKIPS: u32 = 16;

/// Per-user backoff for users whose reads bring nothing new.
///
/// Most people in a circle write rarely, so reading each of them every run spends requests on
/// empty answers. After `n` reads in a row that brought nothing, a user is skipped for `2^(n-1)`
/// runs, capped at [`MAX_SKIPS`]: they are still read, less often. A read that brings events
/// clears the user's state. Exempt users are read every run, however quiet.
#[derive(Default)]
pub struct QuietBackoff {
    inner: Mutex<HashMap<PublicKey, QuietEntry>>,
    exempt: Mutex<HashSet<PublicKey>>,
}

#[derive(Default)]
struct QuietEntry {
    /// Reads in a row that brought nothing.
    empty_reads: u32,
    /// Runs left to skip before the user is read again.
    skips_remaining: u32,
}

impl QuietBackoff {
    /// Consumes one run of the user's skip budget, returning `true` if the user is skipped this run.
    pub async fn consume_skip(&self, user_pk: &PublicKey) -> bool {
        let mut map = self.inner.lock().await;
        match map.get_mut(user_pk) {
            Some(entry) if entry.skips_remaining > 0 => {
                entry.skips_remaining -= 1;
                true
            }
            _ => false,
        }
    }

    /// Reads the user every run from now on, however quiet: someone whose own writes must show at once.
    pub async fn exempt(&self, user_pk: &PublicKey) {
        self.exempt.lock().await.insert(user_pk.clone());
        self.inner.lock().await.remove(user_pk);
    }

    /// Lets the user be backed off as quiet again, as anyone else: someone no longer indexed.
    pub async fn unexempt(&self, user_pk: &PublicKey) {
        self.exempt.lock().await.remove(user_pk);
    }

    /// Records a read of the user that brought nothing.
    pub async fn record_empty(&self, user_pk: &PublicKey) {
        if self.exempt.lock().await.contains(user_pk) {
            return;
        }
        let mut map = self.inner.lock().await;
        let entry = map.entry(user_pk.clone()).or_default();
        entry.empty_reads = entry.empty_reads.saturating_add(1);
        let exponent = (entry.empty_reads - 1).min(MAX_SKIPS.ilog2());
        entry.skips_remaining = (1 << exponent).min(MAX_SKIPS);
    }

    /// Records a read of the user that brought events: they are read every run again.
    pub async fn record_active(&self, user_pk: &PublicKey) {
        self.inner.lock().await.remove(user_pk);
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::random_pk;

    use super::*;

    async fn skipped_runs(backoff: &QuietBackoff, pk: &PublicKey) -> u32 {
        let mut skipped = 0;
        while backoff.consume_skip(pk).await {
            skipped += 1;
        }
        skipped
    }

    #[tokio::test]
    async fn a_user_never_read_is_not_skipped() {
        assert!(!QuietBackoff::default().consume_skip(&random_pk()).await);
    }

    #[tokio::test]
    async fn each_empty_read_doubles_the_runs_skipped_up_to_the_cap() {
        let backoff = QuietBackoff::default();
        let pk = random_pk();
        let mut skips = Vec::new();
        for _ in 0..8 {
            backoff.record_empty(&pk).await;
            skips.push(skipped_runs(&backoff, &pk).await);
        }
        assert_eq!(skips, [1, 2, 4, 8, 16, 16, 16, 16]);
    }

    #[tokio::test]
    async fn an_exempt_user_is_never_skipped() {
        let backoff = QuietBackoff::default();
        let pk = random_pk();
        backoff.record_empty(&pk).await;
        backoff.exempt(&pk).await;
        assert!(
            !backoff.consume_skip(&pk).await,
            "exempting clears a backoff in progress"
        );
        for _ in 0..4 {
            backoff.record_empty(&pk).await;
            assert!(!backoff.consume_skip(&pk).await);
        }
    }

    #[tokio::test]
    async fn a_read_with_events_clears_the_backoff() {
        let backoff = QuietBackoff::default();
        let pk = random_pk();
        backoff.record_empty(&pk).await;
        backoff.record_empty(&pk).await;
        backoff.record_active(&pk).await;
        assert!(!backoff.consume_skip(&pk).await);
        backoff.record_empty(&pk).await;
        assert_eq!(skipped_runs(&backoff, &pk).await, 1);
    }
}
