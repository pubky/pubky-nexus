//! How the Nook reaches a user's index folder: through their session on their homeserver, or a map in memory in tests.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

use async_trait::async_trait;
use pubky::errors::RequestError;
use pubky::CredentialRefreshError;
use pubky::{PubkySession, StorageLock};

/// Reads files of one user's storage. Paths are absolute in that storage (`/priv/app.pubky/v1/index/...`).
#[async_trait]
pub trait IndexFiles: Send + Sync {
    /// The file's bytes, `None` when there is none.
    async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>>;
    /// The files directly in `dir` (ending in `/`), as absolute paths, empty when there is none.
    async fn list(&self, dir: &str) -> anyhow::Result<Vec<String>>;
}

/// Writes files of one user's storage, and holds the homeserver's WebDAV write locks on them.
#[async_trait]
pub trait IndexWrites: IndexFiles {
    /// Every file under `dir` (ending in `/`), at any depth, as absolute paths.
    async fn list_all(&self, dir: &str) -> anyhow::Result<Vec<String>>;
    /// Writes the file without a lock: for a file only this writer writes, as its delta.
    async fn write(&self, path: &str, bytes: Vec<u8>) -> Result<(), WriteError>;
    /// Deletes the file without a lock; a missing file is no error.
    async fn delete(&self, path: &str) -> Result<(), WriteError>;
    /// Takes the exclusive write lock on `path` for `timeout`; the file need not exist.
    async fn lock(&self, path: &str, timeout: Duration) -> Result<FileLock, WriteError>;
    /// Restarts the lock's lifetime.
    async fn refresh_lock(&self, lock: &mut FileLock, timeout: Duration) -> Result<(), WriteError>;
    /// Writes the locked file.
    async fn write_locked(&self, lock: &FileLock, bytes: Vec<u8>) -> Result<(), WriteError>;
    /// Deletes the locked file; the lock stays.
    async fn delete_locked(&self, lock: &FileLock) -> Result<(), WriteError>;
    /// Releases the lock.
    async fn unlock(&self, lock: &FileLock) -> Result<(), WriteError>;
}

/// A write lock this writer holds on one file.
#[derive(Debug, Clone)]
pub struct FileLock {
    path: String,
    token: String,
    timeout: Duration,
    session: Option<StorageLock>,
}

impl FileLock {
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The lifetime the homeserver granted at the last lock or refresh.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

/// Why a write failed, as the homeserver answers it.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// Another writer holds the lock on the file (423).
    #[error("{0} is locked by another writer")]
    Locked(String),
    /// The lock expired or was released (412): take a new one and read the file again.
    #[error("the lock on {0} is gone")]
    LockLost(String),
    /// The file changed since the write was prepared (409): read it again.
    #[error("{0} changed under the write")]
    Conflict(String),
    /// The homeserver has no WebDAV locks (405).
    #[error("the homeserver has no write locks")]
    LocksUnsupported,
    /// The homeserver refused the user's grant (401 or 403): it was revoked, expired, or never allowed this.
    #[error("the homeserver refused the grant ({0})")]
    Denied(u16),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl WriteError {
    fn of(path: &str, error: pubky::Error) -> Self {
        if let Some(status) = denied(&error) {
            return Self::Denied(status);
        }
        let status = match &error {
            pubky::Error::Request(RequestError::Server { status, .. }) => Some(status.as_u16()),
            _ => None,
        };
        match status {
            Some(423) => Self::Locked(path.to_owned()),
            Some(412) => Self::LockLost(path.to_owned()),
            Some(409) => Self::Conflict(path.to_owned()),
            Some(405) => Self::LocksUnsupported,
            _ => Self::Other(error.into()),
        }
    }
}

/// The status, 401 or 403, when the homeserver refused the user's grant: on the request itself, or on the refresh of
/// its bearer the SDK made first.
pub fn denied(error: &pubky::Error) -> Option<u16> {
    let status = match error {
        pubky::Error::Request(RequestError::Server { status, .. }) => Some(status.as_u16()),
        pubky::Error::CredentialRefresh(CredentialRefreshError::Request {
            status: Some(status),
        }) => Some(status.as_u16()),
        _ => None,
    };
    status.filter(|status| matches!(status, 401 | 403))
}

/// Entries asked for per listing page.
const LIST_PAGE: u16 = 500;

/// A user's storage through their session.
pub struct SessionFiles {
    session: PubkySession,
}

impl SessionFiles {
    pub fn new(session: PubkySession) -> Self {
        Self { session }
    }
}

fn is_missing(error: &pubky::Error) -> bool {
    matches!(
        error,
        pubky::Error::Request(RequestError::Server { status, .. })
            if matches!(status.as_u16(), 404 | 410)
    )
}

#[async_trait]
impl IndexFiles for SessionFiles {
    async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        match self.session.storage().get(path).await {
            Ok(response) => Ok(Some(response.bytes().await?.to_vec())),
            Err(error) if is_missing(&error) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn list(&self, dir: &str) -> anyhow::Result<Vec<String>> {
        let mut paths = Vec::new();
        let mut cursor: Option<String> = None;
        let storage = self.session.storage();
        loop {
            let mut builder = storage.list(dir)?.shallow(true).limit(LIST_PAGE);
            if let Some(cursor) = &cursor {
                builder = builder.cursor(cursor);
            }
            let page = match builder.send().await {
                Ok(page) => page,
                Err(error) if is_missing(&error) => return Ok(paths),
                Err(error) => return Err(error.into()),
            };
            let full = page.len() == usize::from(LIST_PAGE);
            cursor = page.last().map(|resource| resource.to_pubky_url());
            // A shallow listing names folders too, with a trailing slash.
            paths.extend(
                page.iter()
                    .map(|resource| resource.path.as_str().to_owned())
                    .filter(|path| !path.ends_with('/')),
            );
            if !full {
                return Ok(paths);
            }
        }
    }
}

#[async_trait]
impl IndexWrites for SessionFiles {
    async fn list_all(&self, dir: &str) -> anyhow::Result<Vec<String>> {
        let mut paths = Vec::new();
        let mut cursor: Option<String> = None;
        let storage = self.session.storage();
        loop {
            let mut builder = storage.list(dir)?.limit(LIST_PAGE);
            if let Some(cursor) = &cursor {
                builder = builder.cursor(cursor);
            }
            let page = match builder.send().await {
                Ok(page) => page,
                Err(error) if is_missing(&error) => return Ok(paths),
                Err(error) => return Err(error.into()),
            };
            let full = page.len() == usize::from(LIST_PAGE);
            cursor = page.last().map(|resource| resource.to_pubky_url());
            paths.extend(
                page.iter()
                    .map(|resource| resource.path.as_str().to_owned())
                    .filter(|path| !path.ends_with('/')),
            );
            if !full {
                return Ok(paths);
            }
        }
    }

    async fn delete(&self, path: &str) -> Result<(), WriteError> {
        match self.session.storage().delete(path).await {
            Ok(_) => Ok(()),
            Err(error) if is_missing(&error) => Ok(()),
            Err(error) => Err(WriteError::of(path, error)),
        }
    }

    async fn write(&self, path: &str, bytes: Vec<u8>) -> Result<(), WriteError> {
        self.session
            .storage()
            .put(path, bytes)
            .await
            .map_err(|error| WriteError::of(path, error))?;
        Ok(())
    }

    async fn lock(&self, path: &str, timeout: Duration) -> Result<FileLock, WriteError> {
        let lock = self
            .session
            .storage()
            .lock(path, timeout)
            .await
            .map_err(|error| WriteError::of(path, error))?;
        Ok(FileLock {
            path: path.to_owned(),
            token: lock.token().to_owned(),
            timeout: lock.timeout(),
            session: Some(lock),
        })
    }

    async fn refresh_lock(&self, lock: &mut FileLock, timeout: Duration) -> Result<(), WriteError> {
        let path = lock.path.clone();
        let held = lock
            .session
            .as_mut()
            .ok_or_else(|| WriteError::LockLost(path.clone()))?;
        self.session
            .storage()
            .refresh_lock(held, timeout)
            .await
            .map_err(|error| WriteError::of(&path, error))?;
        lock.timeout = held.timeout();
        Ok(())
    }

    async fn write_locked(&self, lock: &FileLock, bytes: Vec<u8>) -> Result<(), WriteError> {
        let held = lock
            .session
            .as_ref()
            .ok_or_else(|| WriteError::LockLost(lock.path.clone()))?;
        self.session
            .storage()
            .put_locked(held, bytes)
            .await
            .map_err(|error| WriteError::of(&lock.path, error))?;
        Ok(())
    }

    async fn delete_locked(&self, lock: &FileLock) -> Result<(), WriteError> {
        let held = lock
            .session
            .as_ref()
            .ok_or_else(|| WriteError::LockLost(lock.path.clone()))?;
        match self.session.storage().delete_locked(held).await {
            Ok(_) => Ok(()),
            Err(error) if is_missing(&error) => Ok(()),
            Err(error) => Err(WriteError::of(&lock.path, error)),
        }
    }

    async fn unlock(&self, lock: &FileLock) -> Result<(), WriteError> {
        let held = lock
            .session
            .as_ref()
            .ok_or_else(|| WriteError::LockLost(lock.path.clone()))?;
        self.session
            .storage()
            .unlock(held)
            .await
            .map_err(|error| WriteError::of(&lock.path, error))
    }
}

/// Files in memory, for tests.
#[derive(Default)]
pub struct MemoryFiles {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Per locked path, the lock's token and when it expires, as a homeserver keeps them.
    locks: Mutex<BTreeMap<String, (String, Instant)>>,
    tokens: Mutex<u64>,
    /// Every write is refused as a revoked grant is.
    denied: std::sync::atomic::AtomicBool,
}

impl MemoryFiles {
    /// Refuses every write and lock call from now on with 403, as a homeserver does once the grant is revoked.
    pub fn deny(&self) {
        self.denied.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn refused(&self) -> Result<(), WriteError> {
        if self.denied.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(WriteError::Denied(403));
        }
        Ok(())
    }

    pub fn put(&self, path: &str, bytes: Vec<u8>) {
        self.files.lock().unwrap().insert(path.to_owned(), bytes);
    }

    pub fn remove(&self, path: &str) {
        self.files.lock().unwrap().remove(path);
    }

    /// Every path held, for tests.
    pub fn paths(&self) -> Vec<String> {
        self.files.lock().unwrap().keys().cloned().collect()
    }

    /// The live locks, held while a call checks one and changes it or the files: each call is one step, as on the
    /// homeserver. Always taken before `files`.
    fn locks(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, (String, Instant)>> {
        let mut locks = self.locks.lock().unwrap();
        let now = Instant::now();
        locks.retain(|_, (_, expires)| *expires > now);
        locks
    }
}

/// Checks `lock` is the live lock on its path.
fn check(locks: &BTreeMap<String, (String, Instant)>, lock: &FileLock) -> Result<(), WriteError> {
    match locks.get(&lock.path) {
        Some((token, _)) if *token == lock.token => Ok(()),
        _ => Err(WriteError::LockLost(lock.path.clone())),
    }
}

#[async_trait]
impl IndexWrites for MemoryFiles {
    async fn list_all(&self, dir: &str) -> anyhow::Result<Vec<String>> {
        Ok(self
            .files
            .lock()
            .unwrap()
            .keys()
            .filter(|path| path.starts_with(dir))
            .cloned()
            .collect())
    }

    async fn delete(&self, path: &str) -> Result<(), WriteError> {
        self.refused()?;
        let locks = self.locks();
        if locks.contains_key(path) {
            return Err(WriteError::Locked(path.to_owned()));
        }
        self.remove(path);
        Ok(())
    }

    async fn write(&self, path: &str, bytes: Vec<u8>) -> Result<(), WriteError> {
        self.refused()?;
        let locks = self.locks();
        if locks.contains_key(path) {
            return Err(WriteError::Locked(path.to_owned()));
        }
        self.put(path, bytes);
        Ok(())
    }

    async fn lock(&self, path: &str, timeout: Duration) -> Result<FileLock, WriteError> {
        self.refused()?;
        let mut locks = self.locks();
        if locks.contains_key(path) {
            return Err(WriteError::Locked(path.to_owned()));
        }
        let token = {
            let mut tokens = self.tokens.lock().unwrap();
            *tokens += 1;
            format!("opaquelocktoken:memory-{tokens}")
        };
        locks.insert(path.to_owned(), (token.clone(), Instant::now() + timeout));
        Ok(FileLock {
            path: path.to_owned(),
            token,
            timeout,
            session: None,
        })
    }

    async fn refresh_lock(&self, lock: &mut FileLock, timeout: Duration) -> Result<(), WriteError> {
        self.refused()?;
        let mut locks = self.locks();
        check(&locks, lock)?;
        locks.insert(
            lock.path.clone(),
            (lock.token.clone(), Instant::now() + timeout),
        );
        lock.timeout = timeout;
        Ok(())
    }

    async fn write_locked(&self, lock: &FileLock, bytes: Vec<u8>) -> Result<(), WriteError> {
        self.refused()?;
        let locks = self.locks();
        check(&locks, lock)?;
        self.put(&lock.path, bytes);
        Ok(())
    }

    async fn delete_locked(&self, lock: &FileLock) -> Result<(), WriteError> {
        self.refused()?;
        let locks = self.locks();
        check(&locks, lock)?;
        self.remove(&lock.path);
        Ok(())
    }

    async fn unlock(&self, lock: &FileLock) -> Result<(), WriteError> {
        self.refused()?;
        let mut locks = self.locks();
        check(&locks, lock)?;
        locks.remove(&lock.path);
        Ok(())
    }
}

#[async_trait]
impl IndexFiles for MemoryFiles {
    async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.files.lock().unwrap().get(path).cloned())
    }

    async fn list(&self, dir: &str) -> anyhow::Result<Vec<String>> {
        Ok(self
            .files
            .lock()
            .unwrap()
            .keys()
            .filter(|path| {
                path.strip_prefix(dir)
                    .is_some_and(|name| !name.is_empty() && !name.contains('/'))
            })
            .cloned()
            .collect())
    }
}
