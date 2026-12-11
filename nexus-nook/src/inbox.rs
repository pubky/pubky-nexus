//! N9: strangers' interactions by inbox. pubky-app pings a user's inbox, `/priv/app.pubky/v1/index/`, after a reply,
//! repost or mention aimed at them. While the Nook holds a user's indexer lock it is their one receiver: it long-polls
//! their inbox, saves the sender's posts that point at the user as leaves ([`NookReader::take_ping`]), and acknowledges
//! a ping once the folder holds them. Without a Nook, the device holding the lock receives instead.
//!
//! No inbox cursor is kept: a ping not acknowledged is fetched again, after a restart too, and handling it twice saves
//! nothing twice.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use pubky::{FetchOptions, PubkySession, ReceivedPing};
use tokio::task::AbortHandle;
use tokio::time::{sleep, Instant};
use tracing::{debug, info, warn};

use crate::reader::NookReader;
use crate::schedule::{LockState, Scheduler};

/// The inbox pubky-app and the Nook agree on: the folder of the user's index, which the Nook's grant reads and writes.
pub const INBOX_DIR: &str = "/priv/app.pubky/v1/index/";

/// How long one fetch waits for a ping: the homeserver's maximum.
const FETCH_WAIT: Duration = Duration::from_secs(25);
/// How often a receiver whose user's lock the Nook doesn't hold looks again, and waits after a failed call.
const IDLE: Duration = Duration::from_secs(5);
/// How often the pings left pending (a sender's homeserver down) are fetched again from the oldest.
const RETRY_LEFT_EVERY: Duration = Duration::from_secs(60);
/// Longest a receiver waits for the folder to hold what a ping saved before leaving the ping for the next fetch.
const SAVED_WAIT: Duration = Duration::from_secs(60);

/// A user's inbox, as the Nook's grant session reaches it.
#[async_trait]
pub trait InboxSession: Send + Sync {
    /// Opens the inbox; opening one that is open keeps its pings.
    async fn open(&self) -> anyhow::Result<()>;
    /// The pending pings after `after`, from the oldest without it, waiting up to [`FETCH_WAIT`] for one.
    async fn fetch(&self, after: Option<String>) -> anyhow::Result<Vec<ReceivedPing>>;
    async fn acknowledge(&self, pings: &[ReceivedPing]) -> anyhow::Result<()>;
}

#[async_trait]
impl InboxSession for PubkySession {
    async fn open(&self) -> anyhow::Result<()> {
        Ok(self.inbox().open(INBOX_DIR).await?)
    }

    async fn fetch(&self, after: Option<String>) -> anyhow::Result<Vec<ReceivedPing>> {
        let options = FetchOptions {
            wait: Some(FETCH_WAIT),
            inbox: Some(INBOX_DIR.to_owned()),
            after,
            ..FetchOptions::default()
        };
        Ok(self.inbox().fetch(options).await?)
    }

    async fn acknowledge(&self, pings: &[ReceivedPing]) -> anyhow::Result<()> {
        Ok(self.inbox().acknowledge(pings).await?)
    }
}

/// One receive loop per user the Nook indexes.
pub struct Receivers {
    reader: Arc<NookReader>,
    scheduler: Arc<Scheduler<NookReader>>,
    running: Mutex<HashMap<String, AbortHandle>>,
}

impl Receivers {
    pub fn new(reader: Arc<NookReader>, scheduler: Arc<Scheduler<NookReader>>) -> Self {
        Self {
            reader,
            scheduler,
            running: Mutex::new(HashMap::new()),
        }
    }

    /// Starts receiving `seed`'s pings through `session`, in place of any earlier loop for them.
    pub fn start(&self, seed: &str, session: Arc<dyn InboxSession>) {
        let receiver = Receiver {
            seed: seed.to_owned(),
            session,
            reader: self.reader.clone(),
            scheduler: self.scheduler.clone(),
        };
        let handle = tokio::spawn(receiver.run()).abort_handle();
        if let Some(old) = self.running().insert(seed.to_owned(), handle) {
            old.abort();
        }
    }

    /// Stops receiving `seed`'s pings; those not acknowledged stay for the next receiver.
    pub fn stop(&self, seed: &str) {
        if let Some(handle) = self.running().remove(seed) {
            handle.abort();
        }
    }

    pub fn stop_all(&self) {
        for (_, handle) in self.running().drain() {
            handle.abort();
        }
    }

    fn running(&self) -> std::sync::MutexGuard<'_, HashMap<String, AbortHandle>> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

struct Receiver {
    seed: String,
    session: Arc<dyn InboxSession>,
    reader: Arc<NookReader>,
    scheduler: Arc<Scheduler<NookReader>>,
}

impl Receiver {
    async fn run(self) {
        let seed = self.seed.as_str();
        let mut opened = false;
        let mut after: Option<String> = None;
        let mut from_oldest = Instant::now();
        loop {
            if !opened {
                match self.session.open().await {
                    Ok(()) => {
                        opened = true;
                        info!(seed, "Inbox open");
                    }
                    Err(error) => warn!(seed, %error, "Opening the inbox failed; trying again"),
                }
            }
            // Only the lock holder receives: a device receives while it holds it.
            if self.scheduler.lock_state(seed) != Some(LockState::Held) {
                after = None;
                sleep(IDLE).await;
                continue;
            }
            if from_oldest.elapsed() >= RETRY_LEFT_EVERY {
                after = None;
                from_oldest = Instant::now();
            }
            let pings = match self.session.fetch(after.clone()).await {
                Ok(pings) => pings,
                Err(error) => {
                    debug!(seed, %error, "Fetching pings failed; trying again");
                    sleep(IDLE).await;
                    continue;
                }
            };
            let Some(last) = pings.last() else {
                continue;
            };
            after = Some(last.cursor.clone());
            self.handle(pings).await;
        }
    }

    /// Whether the Nook still holds the user's indexer lock: the one receiver is its holder.
    fn holds_lock(&self) -> bool {
        self.scheduler.lock_state(&self.seed) == Some(LockState::Held)
    }

    /// Saves what each ping points at the user, then acknowledges the pings handled once the folder holds it. Nothing
    /// is handled or acknowledged if the Nook lost the lock meanwhile: a device holding it receives them.
    async fn handle(&self, pings: Vec<ReceivedPing>) {
        let seed = self.seed.as_str();
        if !self.holds_lock() {
            debug!(
                seed,
                "The lock went during the fetch; the pings are left to its holder"
            );
            return;
        }
        let mut handled = Vec::new();
        for ping in pings {
            match self
                .reader
                .take_ping(seed, &ping.sender, ping.payload.as_deref())
                .await
            {
                Ok(_) => handled.push(ping),
                Err(error) => {
                    debug!(seed, sender = ping.sender, %error, "Handling a ping failed; it stays pending")
                }
            }
        }
        if handled.is_empty() {
            return;
        }
        // Every change noted so far, the pings' leaves and any saved earlier and not yet written, must be in the folder.
        if !self.written().await {
            debug!(
                seed,
                "The folder does not hold the pinged posts yet; the pings stay pending"
            );
            return;
        }
        if !self.holds_lock() {
            debug!(
                seed,
                "The lock went before the acknowledgment; the pings are left to its holder"
            );
            return;
        }
        match self.session.acknowledge(&handled).await {
            Ok(()) => info!(seed, pings = handled.len(), "Pings acknowledged"),
            Err(error) => {
                debug!(seed, %error, "Acknowledging pings failed; they are fetched again")
            }
        }
    }

    /// Whether the user's folder holds every change the reader noted for them by now, within [`SAVED_WAIT`]: a write
    /// that ended counts only once its snapshot was taken after them. A folder behind is asked to be written soon.
    async fn written(&self) -> bool {
        let seed = self.seed.as_str();
        let behind = |needed: u64| {
            self.scheduler
                .written_seq(seed)
                .is_some_and(|seq| seq < needed)
        };
        let mut needed = self.reader.change_seq(seed);
        if behind(needed) {
            self.reader.flush_soon(seed);
            needed = self.reader.change_seq(seed);
        }
        let until = Instant::now() + SAVED_WAIT;
        loop {
            match self.scheduler.written_seq(seed) {
                Some(seq) if seq >= needed => return true,
                Some(_) => {}
                None => return false,
            }
            if Instant::now() >= until {
                return false;
            }
            sleep(Duration::from_millis(500)).await;
        }
    }
}
