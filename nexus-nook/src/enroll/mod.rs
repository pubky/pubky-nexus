//! Enrollment: a user lets the Nook index them by approving its own grant request in Pubky Ring.
//!
//! The app asks the Nook for a link (`POST /enroll`, [`http`]), shows it, and the user approves it. The Nook then gets
//! a grant credential, stores it encrypted ([`credentials`]), and starts indexing the user. A restart indexes every
//! stored user again ([`Enroller::restore`]); a user whose indexing fails is tried again every [`RETRY_EVERY`]
//! ([`Enroller::run`]).

pub mod credentials;
pub mod http;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{bail, Context};
use pubky::{AuthFlowKind, Capabilities, ClientId, GrantCredential, Pubky, PubkySession};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::index::layout::INDEX_ROOT;
use crate::store::{denied, SessionFiles, WriteError};
use crate::writer::WriterError;
use crate::Indexing;
use credentials::Credentials;

/// The name the Nook's grants carry, shown to the user when they approve.
pub const CLIENT_ID: &str = "nook";
/// How long an enrollment link waits for the user's approval.
pub const APPROVAL_WAIT: Duration = Duration::from_secs(10 * 60);
/// Links waiting for approval at once; more are refused until some are approved or expire.
pub const MAX_PENDING: usize = 32;
/// Links one caller (one IP address) can have waiting, so a single caller cannot take every slot.
pub const MAX_PENDING_PER_CALLER: usize = 4;
/// How often users whose indexing failed are tried again.
pub const RETRY_EVERY: Duration = Duration::from_secs(60);

/// What the Nook asks a user for: read and write on their index folder, which also holds the indexer lock.
pub fn capabilities() -> Capabilities {
    Capabilities::builder()
        .read_write(INDEX_ROOT)
        .expect("the index root is a valid capability scope")
        .finish()
}

#[derive(Debug, thiserror::Error)]
pub enum EnrollError {
    /// Too many links wait for approval, in all or from this caller.
    #[error("too many enrollments are waiting for approval")]
    Busy,
    #[error(transparent)]
    Flow(#[from] pubky::Error),
}

/// The links waiting for approval, counted per caller.
#[derive(Default)]
struct Waiting(Mutex<HashMap<IpAddr, usize>>);

impl Waiting {
    fn callers(&self) -> MutexGuard<'_, HashMap<IpAddr, usize>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A slot for one more of `caller`'s links, if neither the caller's limit nor the total is reached.
    fn take(self: &Arc<Self>, caller: IpAddr) -> Option<WaitingSlot> {
        let mut callers = self.callers();
        let total: usize = callers.values().sum();
        let mine = callers.get(&caller).copied().unwrap_or(0);
        if total >= MAX_PENDING || mine >= MAX_PENDING_PER_CALLER {
            return None;
        }
        *callers.entry(caller).or_default() += 1;
        Some(WaitingSlot {
            waiting: self.clone(),
            caller,
        })
    }
}

/// One waiting link; dropping it frees the slot.
struct WaitingSlot {
    waiting: Arc<Waiting>,
    caller: IpAddr,
}

impl Drop for WaitingSlot {
    fn drop(&mut self) {
        let mut callers = self.waiting.callers();
        if let Some(count) = callers.get_mut(&self.caller) {
            *count -= 1;
            if *count == 0 {
                callers.remove(&self.caller);
            }
        }
    }
}

/// Starts enrollments and indexes the users who approve them.
pub struct Enroller {
    pubky: Pubky,
    indexing: Arc<Indexing>,
    credentials: Credentials,
    waiting: Arc<Waiting>,
    enrolled: Mutex<BTreeSet<String>>,
    /// Users with a stored credential whose indexing failed, with that credential: tried again by [`Self::run`].
    retry: Mutex<BTreeMap<String, String>>,
    retry_every: Duration,
}

impl Enroller {
    pub fn new(pubky: Pubky, indexing: Arc<Indexing>, credentials: Credentials) -> Self {
        Self {
            pubky,
            indexing,
            credentials,
            waiting: Arc::default(),
            enrolled: Mutex::new(BTreeSet::new()),
            retry: Mutex::new(BTreeMap::new()),
            retry_every: RETRY_EVERY,
        }
    }

    /// Tries failed users again every `every` instead of [`RETRY_EVERY`], as tests do.
    pub fn with_retry_every(mut self, every: Duration) -> Self {
        self.retry_every = every;
        self
    }

    /// Starts a grant request for `caller` and returns the link the user approves. Their approval is awaited in the
    /// background for [`APPROVAL_WAIT`]; once it comes, they are indexed.
    pub fn start(self: &Arc<Self>, caller: IpAddr) -> Result<String, EnrollError> {
        let slot = self.waiting.take(caller).ok_or(EnrollError::Busy)?;
        let flow = self.pubky.start_grant_auth_flow(
            &capabilities(),
            AuthFlowKind::signin(),
            ClientId::new(CLIENT_ID).expect("the client id is valid"),
        )?;
        let url = flow.authorization_url().to_string();
        let this = self.clone();
        tokio::spawn(async move {
            let approved = tokio::time::timeout(APPROVAL_WAIT, flow.await_credential()).await;
            drop(slot);
            match approved {
                Ok(Ok(credential)) => {
                    if let Err(error) = this.enroll(credential).await {
                        warn!(%error, "Enrollment failed");
                    }
                }
                Ok(Err(error)) => warn!(%error, "An enrollment was not approved"),
                Err(_) => debug!("An enrollment link expired"),
            }
        });
        Ok(url)
    }

    /// Stores an approved credential and indexes its user; if indexing fails, it is tried again later.
    pub async fn enroll(&self, credential: GrantCredential) -> anyhow::Result<()> {
        let secret = credential
            .export_local_secret()
            .await
            .context("the credential cannot be exported for a restart")?;
        let session = PubkySession::from_grant_credential(self.pubky.client().clone(), credential);
        let user = session.info().public_key().z32();
        self.credentials.save(&user, &secret)?;
        info!(user, "Enrolled");
        // Enrolling again, as after revoking the Nook's earlier grant, indexes the user afresh with the new one.
        if self.enrolled().remove(&user) {
            self.indexing.remove_user(&user).await;
        }
        self.retry().remove(&user);
        match self.index(user.clone(), session).await {
            Ok(()) => {}
            Err(error) if is_denied(&error) => self.forget(&user, &secret, &error),
            Err(error) => {
                warn!(user, %error, "Indexing an enrolled user failed; trying again later");
                self.retry().insert(user, secret);
            }
        }
        Ok(())
    }

    /// Indexes every stored user again, as after a restart; how many are indexed is returned. The others are tried
    /// again every [`RETRY_EVERY`] while [`Self::run`] runs.
    pub async fn restore(&self) -> anyhow::Result<usize> {
        let mut restored = 0;
        for (user, secret) in self.credentials.load_all()? {
            if self.reopen(&user, &secret).await {
                restored += 1;
            }
        }
        Ok(restored)
    }

    /// Tries the users whose indexing failed again every [`RETRY_EVERY`] (or [`Self::with_retry_every`]), until
    /// `shutdown` turns true.
    ///
    /// It also handles the users the scheduler dropped because their homeserver refused the grant: they are no longer
    /// indexed, and their stored credential is tried once more. Refused again, it is deleted; one that works (a newer
    /// enrollment, or a refusal that passed) indexes them again.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) {
        let mut next_retry = tokio::time::Instant::now() + self.retry_every;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(next_retry) => {}
                () = self.indexing.scheduler.revoked_notified() => {}
                _ = shutdown.wait_for(|stop| *stop) => return,
            }
            for user in self.indexing.scheduler.take_revoked() {
                self.refused(&user).await;
            }
            if tokio::time::Instant::now() < next_retry {
                continue;
            }
            next_retry = tokio::time::Instant::now() + self.retry_every;
            let waiting: Vec<(String, String)> = self
                .retry()
                .iter()
                .map(|(user, secret)| (user.clone(), secret.clone()))
                .collect();
            for (user, secret) in waiting {
                self.reopen(&user, &secret).await;
            }
        }
    }

    /// The users being indexed.
    pub fn users(&self) -> Vec<String> {
        self.enrolled().iter().cloned().collect()
    }

    /// The users whose indexing failed, waiting to be tried again.
    pub fn retrying(&self) -> Vec<String> {
        self.retry().keys().cloned().collect()
    }

    fn enrolled(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.enrolled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn retry(&self) -> MutexGuard<'_, BTreeMap<String, String>> {
        self.retry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Opens a session from `user`'s stored `secret` and indexes them. A failure keeps them for the next retry, and
    /// whether they are indexed is returned.
    async fn reopen(&self, user: &str, secret: &str) -> bool {
        let indexed = self.open(user, secret).await;
        match indexed {
            Ok(()) => {
                self.retry().remove(user);
                true
            }
            Err(error) if is_denied(&error) => {
                self.forget(user, secret, &error);
                false
            }
            Err(error) => {
                warn!(user, %error, "Indexing a stored user failed; trying again later");
                self.retry().insert(user.to_owned(), secret.to_owned());
                false
            }
        }
    }

    /// Opens a session from `secret` and indexes `user` with it.
    async fn open(&self, user: &str, secret: &str) -> anyhow::Result<()> {
        match PubkySession::import_grant_secret(secret, Some(self.pubky.client().clone())).await {
            Ok(session) => self.index(user.to_owned(), session).await,
            Err(error) => Err(anyhow::Error::from(error).context("opening a session")),
        }
    }

    /// `user` was dropped because their homeserver refused the grant: they are no longer indexed, and their stored
    /// credential is tried once more.
    async fn refused(&self, user: &str) {
        self.enrolled().remove(user);
        self.indexing.remove_user(user).await;
        match self.credentials.load(user) {
            Ok(Some(secret)) => {
                self.reopen(user, &secret).await;
            }
            Ok(None) => {
                self.retry().remove(user);
            }
            Err(error) => warn!(user, %error, "The stored credential cannot be read"),
        }
    }

    /// Forgets `secret`, the credential of `user` their homeserver refused: deleted if it is still the one stored, and
    /// not retried. Their index folder stays theirs.
    fn forget(&self, user: &str, secret: &str, error: &anyhow::Error) {
        // Only the refused credential is forgotten: one a newer enrollment saved meanwhile stays, and so does its retry.
        {
            let mut retry = self.retry();
            if retry.get(user).is_some_and(|waiting| waiting == secret) {
                retry.remove(user);
            }
        }
        match self.credentials.delete_if_same(user, secret) {
            Ok(true) => {
                info!(user, %error, "The grant was refused; the user is no longer indexed and the credential is deleted")
            }
            Ok(false) => {
                info!(user, %error, "An older grant was refused; the newer credential stays")
            }
            Err(error) => warn!(user, %error, "Deleting the credential failed"),
        }
    }

    async fn index(&self, user: String, session: PubkySession) -> anyhow::Result<()> {
        if session.info().public_key().z32() != user {
            bail!("the credential stored for {user} is another user's");
        }
        // Enrolling again only replaces the stored credential: the running index keeps its session.
        if !self.enrolled().insert(user.clone()) {
            info!(user, "Already indexed");
            return Ok(());
        }
        let inbox = Arc::new(session.clone());
        match self
            .indexing
            .add_user(&user, Arc::new(SessionFiles::new(session)))
            .await
        {
            Ok(report) => {
                self.indexing.inbox.start(&user, inbox);
                info!(
                    user,
                    applied = report.applied.len(),
                    refused = report.refused.len(),
                    pending = report.pending.len(),
                    "Indexing"
                );
                Ok(())
            }
            Err(error) => {
                self.enrolled().remove(&user);
                Err(error.into())
            }
        }
    }
}

/// Whether `error` is the homeserver refusing the user's grant (401 or 403).
fn is_denied(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<pubky::Error>()
            .is_some_and(|error| denied(error).is_some())
            || matches!(
                cause.downcast_ref::<WriterError>(),
                Some(WriterError::Write(WriteError::Denied(_)))
            )
            || matches!(
                cause.downcast_ref::<WriteError>(),
                Some(WriteError::Denied(_))
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_caller_cannot_take_every_waiting_slot() {
        let waiting = Arc::new(Waiting::default());
        let caller = |n: u8| IpAddr::from([10, 0, 0, n]);
        let mut held: Vec<WaitingSlot> = (0..MAX_PENDING_PER_CALLER)
            .map(|_| {
                waiting
                    .take(caller(1))
                    .expect("a slot under the caller's limit")
            })
            .collect();
        assert!(waiting.take(caller(1)).is_none());
        assert!(waiting.take(caller(2)).is_some());

        // A slot comes back when its link is approved or expires.
        held.pop();
        assert!(waiting.take(caller(1)).is_some());
    }

    #[test]
    fn the_total_stays_capped_across_callers() {
        let waiting = Arc::new(Waiting::default());
        let held: Vec<WaitingSlot> = (0..MAX_PENDING)
            .map(|n| {
                let caller = IpAddr::from([10, 0, (n / MAX_PENDING_PER_CALLER) as u8, 1]);
                waiting.take(caller).expect("a slot under the total")
            })
            .collect();
        assert!(waiting.take(IpAddr::from([192, 168, 0, 1])).is_none());
        drop(held);
        assert!(waiting.callers().is_empty());
    }
}
