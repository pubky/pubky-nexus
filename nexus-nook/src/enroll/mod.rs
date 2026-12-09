//! Enrollment: a user lets the Nook index them by approving its own grant request in Pubky Ring.
//!
//! The app asks the Nook for a link (`POST /enroll`, [`http`]), shows it, and the user approves it. The Nook then gets
//! a grant credential, stores it encrypted ([`credentials`]), and starts indexing the user. A restart indexes every
//! stored user again ([`Enroller::restore`]).

pub mod credentials;
pub mod http;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context};
use pubky::{AuthFlowKind, Capabilities, ClientId, GrantCredential, Pubky, PubkySession};
use tracing::{debug, info, warn};

use crate::index::layout::INDEX_ROOT;
use crate::store::SessionFiles;
use crate::Indexing;
use credentials::Credentials;

/// The name the Nook's grants carry, shown to the user when they approve.
pub const CLIENT_ID: &str = "nook";
/// How long an enrollment link waits for the user's approval.
pub const APPROVAL_WAIT: Duration = Duration::from_secs(10 * 60);
/// Links waiting for approval at once; more are refused until some are approved or expire.
pub const MAX_PENDING: usize = 32;

/// What the Nook asks a user for: read and write on their index folder, which also holds the indexer lock.
pub fn capabilities() -> Capabilities {
    Capabilities::builder()
        .read_write(INDEX_ROOT)
        .expect("the index root is a valid capability scope")
        .finish()
}

#[derive(Debug, thiserror::Error)]
pub enum EnrollError {
    /// Too many links wait for approval.
    #[error("too many enrollments are waiting for approval")]
    Busy,
    #[error(transparent)]
    Flow(#[from] pubky::Error),
}

/// Starts enrollments and indexes the users who approve them.
pub struct Enroller {
    pubky: Pubky,
    indexing: Arc<Indexing>,
    credentials: Credentials,
    pending: AtomicUsize,
    enrolled: Mutex<BTreeSet<String>>,
}

impl Enroller {
    pub fn new(pubky: Pubky, indexing: Arc<Indexing>, credentials: Credentials) -> Self {
        Self {
            pubky,
            indexing,
            credentials,
            pending: AtomicUsize::new(0),
            enrolled: Mutex::new(BTreeSet::new()),
        }
    }

    /// Starts a grant request and returns the link the user approves. Their approval is awaited in the background
    /// for [`APPROVAL_WAIT`]; once it comes, they are indexed.
    pub fn start(self: &Arc<Self>) -> Result<String, EnrollError> {
        if self.pending.fetch_add(1, Ordering::SeqCst) >= MAX_PENDING {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            return Err(EnrollError::Busy);
        }
        let flow = match self.pubky.start_grant_auth_flow(
            &capabilities(),
            AuthFlowKind::signin(),
            ClientId::new(CLIENT_ID).expect("the client id is valid"),
        ) {
            Ok(flow) => flow,
            Err(error) => {
                self.pending.fetch_sub(1, Ordering::SeqCst);
                return Err(error.into());
            }
        };
        let url = flow.authorization_url().to_string();
        let this = self.clone();
        tokio::spawn(async move {
            let approved = tokio::time::timeout(APPROVAL_WAIT, flow.await_credential()).await;
            this.pending.fetch_sub(1, Ordering::SeqCst);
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

    /// Stores an approved credential and indexes its user.
    pub async fn enroll(&self, credential: GrantCredential) -> anyhow::Result<()> {
        let secret = credential
            .export_local_secret()
            .await
            .context("the credential cannot be exported for a restart")?;
        let session = PubkySession::from_grant_credential(self.pubky.client().clone(), credential);
        let user = session.info().public_key().z32();
        self.credentials.save(&user, &secret)?;
        info!(user, "Enrolled");
        self.index(user, session).await
    }

    /// Indexes every stored user again, as after a restart. A user whose credential no longer opens a session is
    /// skipped and kept for the next start; how many users are indexed is returned.
    pub async fn restore(&self) -> anyhow::Result<usize> {
        let mut restored = 0;
        for (user, secret) in self.credentials.load_all()? {
            let session =
                match PubkySession::import_grant_secret(&secret, Some(self.pubky.client().clone()))
                    .await
                {
                    Ok(session) => session,
                    Err(error) => {
                        warn!(user, %error, "A stored credential does not open a session; skipped");
                        continue;
                    }
                };
            match self.index(user.clone(), session).await {
                Ok(()) => restored += 1,
                Err(error) => warn!(user, %error, "Indexing a stored user failed; skipped"),
            }
        }
        Ok(restored)
    }

    /// The users being indexed.
    pub fn users(&self) -> Vec<String> {
        self.enrolled().iter().cloned().collect()
    }

    fn enrolled(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        self.enrolled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
        match self
            .indexing
            .add_user(&user, Arc::new(SessionFiles::new(session)))
            .await
        {
            Ok(report) => {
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
