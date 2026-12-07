//! How the Nook reaches a user's index folder: through their session on their homeserver, or a map in memory in tests.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use pubky::errors::RequestError;
use pubky::PubkySession;

/// Reads files of one user's storage. Paths are absolute in that storage (`/priv/app.pubky/v1/index/...`).
#[async_trait]
pub trait IndexFiles: Send + Sync {
    /// The file's bytes, `None` when there is none.
    async fn read(&self, path: &str) -> anyhow::Result<Option<Vec<u8>>>;
    /// The files directly in `dir` (ending in `/`), as absolute paths, empty when there is none.
    async fn list(&self, dir: &str) -> anyhow::Result<Vec<String>>;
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

/// Files in memory, for tests.
#[derive(Default)]
pub struct MemoryFiles {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl MemoryFiles {
    pub fn put(&self, path: &str, bytes: Vec<u8>) {
        self.files.lock().unwrap().insert(path.to_owned(), bytes);
    }

    pub fn remove(&self, path: &str) {
        self.files.lock().unwrap().remove(path);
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
