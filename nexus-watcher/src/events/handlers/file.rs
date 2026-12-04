//! The file handlers: a `pubky.app` file is a metadata object whose blob is downloaded and kept
//! with a `File` node; a `social/v1` file is raw bytes at its own address, kept on disk alone.
//! Both live in the folder [`file_folder`] picks by the id, and the one DEL handler picks the
//! same way.

use crate::events::translation::legacy_v0::read_blob;
use crate::events::translation::social_v1::read_v1_file;
use crate::events::{parse_resource, EventProcessorError};
use pubky::PublicKey;
use pubky_watcher::ResourceReader;

use nexus_common::media::{file_folder, is_v1_file_id, FileVariant, V1_FILES_DIR};
use nexus_common::models::user::UserIngestor;
use nexus_common::models::{file::FileDetails, traits::Collection};
use pubky_social_specs::{file_uri_builder, PubkyId};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::fs::{self, remove_dir_all};
use tokio::io::AsyncWriteExt;
use tracing::{debug, warn};

use crate::events::inputs::{FileInput, ResourceKey};

/// Where a `social/v1` file is written before it is renamed into its folder, under
/// [`V1_FILES_DIR`] so the rename stays on one filesystem. The watcher's own: not the API's
/// `.tmp` beside the variants, which it sweeps by age and treats as its own.
const V1_TEMP_DIR: &str = ".tmp";

/// Distinguishes the temp files of the loops (primary, external, retry) that may write one file
/// at once in this process; the process id separates processes sharing the folder.
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[tracing::instrument(name = "file.put", skip_all, fields(user_id = %key.owner_id, file_id = %key.resource_id))]
pub async fn sync_put(
    file: FileInput,
    key: ResourceKey,
    files_path: &Path,
    ingestor: &UserIngestor,
    client: &dyn ResourceReader,
    hs_pubkey: &PublicKey,
) -> Result<(), EventProcessorError> {
    debug!("Indexing file");

    ingest(
        &key.owner_id,
        &key.resource_id,
        &file,
        files_path,
        ingestor,
        client,
        hs_pubkey,
    )
    .await?;

    let file_details = file.into_details(&key);
    file_details.put_to_graph().await?;

    Ok(())
}

/// Downloads the blob `file` names and writes it as the file's `main` variant.
///
/// The translator has already parsed `src` into [`FileInput::blob`], so what is left is the
/// I/O: refuse a blob hosted on a blacklisted homeserver, fetch it, check the bytes against the
/// id in the address, write them. A mismatch is spec validation and never retried.
///
/// `user_id`'s own blob is read from `hs_pubkey`, the one that delivered the file's event.
/// That homeserver need not host another user, so another user's blob is read from the
/// homeserver its owner publishes.
// TODO: Move it into its own process, server, etc
#[tracing::instrument(name = "file.ingest", skip_all, fields(user_id = %user_id, file_id = %file_id))]
async fn ingest(
    user_id: &PubkyId,
    file_id: &str,
    file: &FileInput,
    files_path: &Path,
    ingestor: &UserIngestor,
    client: &dyn ResourceReader,
    hs_pubkey: &PublicKey,
) -> Result<(), EventProcessorError> {
    // Refuse to download content hosted on a blacklisted HS
    ingestor
        .ensure_hs_not_blacklisted(&file.blob.owner_id)
        .await
        .inspect_err(|e| warn!("Aborting file ingest: source {}: {e}", file.src))?;

    let source = parse_resource(&file.src)?;
    let blob = if file.blob.owner_id == *user_id {
        client.read_blob(hs_pubkey, &source).await?
    } else {
        client.read_blob_by_record(&source).await?
    };
    let bytes = read_blob(blob, &file.blob.blob_id)?;

    let full_path = files_path.join(file_folder(user_id.as_ref(), file_id));
    write_main_variant(&full_path, &bytes)
        .await
        .map_err(EventProcessorError::static_save_failed)
}

/// Writes `bytes` to `<dir>/main`, creating `dir` if it does not exist.
///
/// An existing file is overwritten, which is what re-indexing an already
/// downloaded file relies on.
async fn write_main_variant(dir: &Path, bytes: &[u8]) -> std::io::Result<()> {
    fs::create_dir_all(dir).await?;

    fs::write(dir.join(FileVariant::Main.to_string()), bytes).await
}

/// Stores the `social/v1` file `key` names, whose address is the hash of its bytes: downloads
/// it from `hs_pubkey`, the one that delivered its event, checks it against `hash` and writes
/// it as `main`. No graph write: a v1 file has no metadata and no node.
///
/// In order: a `main` already on disk ends it with no fetch, since an address names exact bytes
/// and every write checks the hash, so a replayed batch costs nothing; the owner's homeserver
/// is checked against the blacklist; the bytes are fetched under the file cap, over it being
/// [`EventProcessorError::FetchSizeExceeded`]; bytes that don't hash to the address are
/// [`EventProcessorError::SpecValidation`], neither retried; a failed write is
/// [`EventProcessorError::StaticSaveFailed`] and retried, as for a `pubky.app` file, and so is
/// a check for `main` that fails other than by absence, mapped here and not left to the
/// catch-all conversion. A homeserver 404 is the fetch error it is for every PUT.
#[tracing::instrument(name = "file.put_v1", skip_all, fields(user_id = %key.owner_id, file_id = %key.resource_id))]
pub async fn sync_put_v1(
    key: ResourceKey,
    hash: &str,
    files_path: &Path,
    ingestor: &UserIngestor,
    client: &dyn ResourceReader,
    hs_pubkey: &PublicKey,
) -> Result<(), EventProcessorError> {
    let folder = files_path.join(file_folder(key.owner_id.as_ref(), &key.resource_id));
    if fs::try_exists(main_path(&folder))
        .await
        .map_err(EventProcessorError::static_save_failed)?
    {
        debug!("File is already on disk; nothing to fetch");
        return Ok(());
    }
    debug!("Indexing v1 file");

    ingestor
        .ensure_hs_not_blacklisted(&key.owner_id)
        .await
        .inspect_err(|e| warn!("Aborting v1 file ingest: owner {}: {e}", key.owner_id))?;

    let source = parse_resource(&file_uri_builder(
        key.owner_id.to_string(),
        key.resource_id.clone(),
    ))?;
    let bytes = read_v1_file(client.read_blob(hs_pubkey, &source).await?, hash).await?;

    write_v1_main(files_path, &folder, &bytes)
        .await
        .map_err(EventProcessorError::static_save_failed)
}

/// The `main` variant inside a file's folder. The flip's copy reads and checks it too.
pub(crate) fn main_path(folder: &Path) -> PathBuf {
    folder.join(FileVariant::Main.to_string())
}

/// Writes `bytes` to a new file at `path` and syncs it to disk before returning, so a rename
/// that follows never puts a file whose bytes are still in the page cache under its final name.
async fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = fs::File::create(path).await?;
    file.write_all(bytes).await?;
    file.sync_all().await
}

/// Writes `bytes` as the `main` of the `social/v1` file whose folder is `folder`, under
/// `files_path`: into a temp file in `files_path/v1/.tmp` first, synced to disk, then a rename
/// into place. Never a direct write: a crash, a power loss included, leaves no partial file
/// under the final name, so an existing `main` always means a complete one, and a `main` being served is replaced whole, never
/// truncated while a reader has it open. The folder is made only once the temp file is
/// written, right before the rename, so a failed write leaves no empty folder under the final
/// name; a failed rename removes the temp file, and the folder too when this call made it.
///
/// The flip's copy writes through here too, so both writers leave the same thing on disk.
pub(crate) async fn write_v1_main(
    files_path: &Path,
    folder: &Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    let temp_dir = files_path.join(V1_FILES_DIR).join(V1_TEMP_DIR);
    fs::create_dir_all(&temp_dir).await?;

    let name = folder
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp_path = temp_dir.join(format!(
        "{name}.{}.{}",
        std::process::id(),
        TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));

    let renamed = async {
        write_synced(&temp_path, bytes).await?;
        let created = create_folder(folder).await?;
        let renamed = fs::rename(&temp_path, main_path(folder)).await;
        if renamed.is_err() && created {
            // Only an empty folder goes: a rename that failed put nothing into it.
            let _ = fs::remove_dir(folder).await;
        }
        renamed
    }
    .await;
    if renamed.is_err() {
        // Best effort: a temp file left behind holds no address, so nothing serves it.
        let _ = fs::remove_file(&temp_path).await;
    }
    renamed
}

/// Makes `folder`, and its parents; `true` when this call made the folder itself, `false` when
/// it was there already.
async fn create_folder(folder: &Path) -> std::io::Result<bool> {
    if let Some(parent) = folder.parent() {
        fs::create_dir_all(parent).await?;
    }
    match fs::create_dir(folder).await {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// The names left in the watcher's temp folder under `files_path`; for the tests of both
/// writers through [`write_v1_main`], the handler's and the flip's copy.
#[cfg(test)]
pub(crate) async fn temp_files(files_path: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(mut entries) = fs::read_dir(files_path.join(V1_FILES_DIR).join(V1_TEMP_DIR)).await
    else {
        return names;
    };
    while let Some(entry) = entries.next_entry().await.unwrap() {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names
}

/// Deletes the file `key` names, of either epoch, picking what to remove by the id. A
/// `social/v1` file has no `File` node: its folder goes, and nothing else, so a DEL of `H.png`
/// leaves `H.bin` and every legacy folder alone. A `pubky.app` file's node and folder go.
/// Deleting what isn't there is a no-op either way; a removal that fails otherwise is
/// [`EventProcessorError::StaticSaveFailed`], a counted retry as for a failed write, mapped
/// here and not left to the catch-all conversion.
#[tracing::instrument(name = "file.del", skip_all, fields(user_id = %key.owner_id, file_id = %key.resource_id))]
pub async fn del(key: ResourceKey, files_path: &Path) -> Result<(), EventProcessorError> {
    debug!("Deleting file");
    if !is_v1_file_id(&key.resource_id) {
        let result = FileDetails::get_by_ids(&[&[&key.owner_id, &key.resource_id]]).await?;

        if result.is_empty() {
            return Ok(());
        }

        if let Some(file_details) = &result[0] {
            file_details.delete().await?;
        }
    }

    let full_path = files_path.join(file_folder(key.owner_id.as_ref(), &key.resource_id));
    remove_folder(&full_path).await
}

/// Removes `folder` and everything in it; a folder that is not there is a no-op. Any other
/// failure is [`EventProcessorError::StaticSaveFailed`], a counted retry as for a failed write.
async fn remove_folder(folder: &Path) -> Result<(), EventProcessorError> {
    match remove_dir_all(folder).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(EventProcessorError::static_save_failed(e))
        }
        _ => Ok(()),
    }
}

/// The key a takedown of the owner's blob `hash` is recorded under and looked up by: the
/// `social/v1` file address with no extension, `…/files/{hash}`, which no file has (a v1 file id
/// is `{hash}.{ext}`). The bytes are the content a takedown removes, so the key names them rather
/// than one upload: it holds against the same bytes under any extension, and against the copy
/// the flip makes of a v0 file, whatever extension the flip picks once the tagged upload's node
/// is gone and another upload names the blob.
pub fn blob_takedown_key(owner_id: &str, hash: &str) -> String {
    file_uri_builder(owner_id.to_string(), hash.to_string())
}

/// The blob a `social/v1` file id names: the `{hash}` before its extension.
pub fn blob_of(file_id: &str) -> &str {
    file_id.split_once('.').map_or(file_id, |(hash, _)| hash)
}

/// Removes every `social/v1` folder of the owner's blob `hash`, `v1/<owner>/{hash}.*`: a
/// moderator's takedown removes the bytes under every extension, where a user's own DEL
/// ([`del`]) removes the one address it names. A missing owner folder is a no-op; any other
/// failure is [`EventProcessorError::StaticSaveFailed`], as for [`del`].
#[tracing::instrument(name = "file.del_blob", skip_all, fields(user_id = %owner_id, hash = %hash))]
pub async fn del_blob(
    owner_id: &PubkyId,
    hash: &str,
    files_path: &Path,
) -> Result<(), EventProcessorError> {
    let owner_folder = files_path.join(V1_FILES_DIR).join(owner_id.as_ref());
    let mut entries = match fs::read_dir(&owner_folder).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(EventProcessorError::static_save_failed(e)),
    };
    let prefix = format!("{hash}.");
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(EventProcessorError::static_save_failed)?
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix) {
            debug!(file_id = %name, "Deleting a file of the taken-down blob");
            remove_folder(&entry.path()).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read_main(dir: &Path) -> Vec<u8> {
        fs::read(dir.join("main")).await.unwrap()
    }

    /// A blob's takedown removes every v1 folder of its bytes, `H.png` and `H.bin` alike, and
    /// leaves another blob's folder and the legacy folders alone.
    #[tokio_shared_rt::test(shared)]
    async fn del_blob_removes_every_extension_of_the_blob_and_nothing_else() {
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let owner =
            PubkyId::try_from("operrr8wsbpr3ue9d4qj41ge1kcc6r7fdiy6o3ugjrrhi4y77rdo").unwrap();
        let hash = "8Z8CWH8NVYQY39ZEBFGKQWWEKG";
        let folders: Vec<PathBuf> = [
            format!("{hash}.png"),
            format!("{hash}.bin"),
            "9Z8CWH8NVYQY39ZEBFGKQWWEKG.png".to_string(),
            "0032SSN7Q4EVG".to_string(),
        ]
        .iter()
        .map(|id| tmp_dir.path().join(file_folder(owner.as_ref(), id)))
        .collect();
        for folder in &folders {
            fs::create_dir_all(folder).await.unwrap();
            fs::write(folder.join("main"), b"bytes").await.unwrap();
        }

        del_blob(&owner, hash, tmp_dir.path()).await.unwrap();

        assert!(!folders[0].exists(), "H.png must go");
        assert!(!folders[1].exists(), "H.bin must go");
        assert!(folders[2].exists(), "another blob's folder stays");
        assert!(folders[3].exists(), "the legacy folder stays");
    }

    #[tokio_shared_rt::test(shared)]
    async fn write_main_variant_creates_new_file() {
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let dir = tmp_dir.path().join("user1").join("file1");
        write_main_variant(&dir, b"hello world")
            .await
            .expect("write_main_variant should succeed for a new file");

        assert_eq!(read_main(&dir).await, b"hello world");
    }

    #[tokio_shared_rt::test(shared)]
    async fn write_main_variant_overwrites_existing_file() {
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let dir = tmp_dir.path().join("user1").join("file1");
        write_main_variant(&dir, b"first write")
            .await
            .expect("first write_main_variant should succeed");

        // Writing again simulates re-indexing when the file already exists on disk.
        // The second payload is shorter than the first, so a write without truncation
        // would leave stale trailing bytes and fail the assertion below.
        write_main_variant(&dir, b"second").await.expect(
            "write_main_variant should succeed even when file already exists (re-indexing)",
        );

        assert_eq!(read_main(&dir).await, b"second");
    }

    /// An I/O failure must be reported, not swallowed: the caller maps the error to
    /// `EventProcessorError::static_save_failed` so the event is retried instead of
    /// indexing URLs that point at a `main` that was never written.
    ///
    /// What fails here is opening `main` for writing. A failure part-way through the
    /// write has no portable way to provoke and is covered by construction instead:
    /// `fs::write` returns `write_all`'s error directly.
    #[tokio_shared_rt::test(shared)]
    async fn write_main_variant_propagates_io_error() {
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let dir = tmp_dir.path().join("user1").join("file1");
        // A directory where `main` should go: creating the parent still succeeds, but
        // `main` cannot be opened for writing, on any platform.
        fs::create_dir_all(dir.join(FileVariant::Main.to_string()))
            .await
            .unwrap();
        write_main_variant(&dir, b"hello world")
            .await
            .expect_err("write_main_variant should surface the failure to open `main`");
    }

    // ---- the v1 writer ------------------------------------------------------------------

    /// The v1 file's folder under `files_path`, as the handler builds it.
    fn v1_folder(files_path: &Path) -> PathBuf {
        files_path.join(file_folder("owner", "8Z8CWH8NVYQY39ZEBFGKQWWEKG.png"))
    }

    /// A write lands as `main` in the file's folder, inside `v1/`, and leaves nothing in the
    /// temp folder: the temp file is consumed by the rename.
    #[tokio_shared_rt::test(shared)]
    async fn write_v1_main_writes_main_through_the_temp_folder() {
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let folder = v1_folder(tmp_dir.path());

        write_v1_main(tmp_dir.path(), &folder, b"hello world")
            .await
            .expect("a first write succeeds");

        assert_eq!(read_main(&folder).await, b"hello world");
        assert!(folder.starts_with(tmp_dir.path().join("v1")));
        assert!(
            temp_files(tmp_dir.path()).await.is_empty(),
            "the temp file is consumed by the rename"
        );
    }

    /// A second write replaces `main` whole, shorter bytes included, so a reader sees the old
    /// file or the new one and never a truncated mix.
    #[tokio_shared_rt::test(shared)]
    async fn write_v1_main_replaces_an_existing_main_whole() {
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let folder = v1_folder(tmp_dir.path());
        write_v1_main(tmp_dir.path(), &folder, b"first write")
            .await
            .unwrap();

        write_v1_main(tmp_dir.path(), &folder, b"second")
            .await
            .expect("a rewrite succeeds");

        assert_eq!(read_main(&folder).await, b"second");
        assert!(temp_files(tmp_dir.path()).await.is_empty());
    }

    /// A failed temp write leaves nothing under the final name: the folder is made only once
    /// the temp file is written, so a write that fails, here into a temp folder that cannot be
    /// written, leaves no empty folder, not even the owner's, for a reader to find.
    #[cfg(unix)]
    #[tokio_shared_rt::test(shared)]
    async fn write_v1_main_failed_temp_write_leaves_no_folder_under_the_final_name() {
        use std::os::unix::fs::PermissionsExt;

        let tmp_dir = tempfile::TempDir::new().unwrap();
        let folder = v1_folder(tmp_dir.path());
        let temp_dir = tmp_dir.path().join(V1_FILES_DIR).join(V1_TEMP_DIR);
        fs::create_dir_all(&temp_dir).await.unwrap();
        fs::set_permissions(&temp_dir, std::fs::Permissions::from_mode(0o555))
            .await
            .unwrap();

        let result = write_v1_main(tmp_dir.path(), &folder, b"hello world").await;

        fs::set_permissions(&temp_dir, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();
        result.expect_err("the failed temp write is reported");
        assert!(!folder.exists(), "no folder is made under the final name");
        assert!(
            !tmp_dir.path().join(V1_FILES_DIR).join("owner").exists(),
            "nor the owner's folder"
        );
        assert!(temp_files(tmp_dir.path()).await.is_empty());
    }

    /// A failed rename reports its error and removes the temp file, so a failure leaves no
    /// partial file under the final name and nothing in the temp folder. The folder was there
    /// before the call, so it stays: only a folder this call made is removed, and no file
    /// system state makes a rename into a folder just made fail, so that branch holds by
    /// construction.
    #[tokio_shared_rt::test(shared)]
    async fn write_v1_main_propagates_io_error_and_leaves_no_temp_file() {
        let tmp_dir = tempfile::TempDir::new().unwrap();
        let folder = v1_folder(tmp_dir.path());
        // A non-empty directory where `main` should go: the rename over it fails on any
        // platform, after the temp file was written.
        fs::create_dir_all(main_path(&folder).join("occupied"))
            .await
            .unwrap();

        write_v1_main(tmp_dir.path(), &folder, b"hello world")
            .await
            .expect_err("the failed rename is reported");

        assert!(main_path(&folder).is_dir(), "nothing was written over it");
        assert!(
            folder.is_dir(),
            "a folder that was there before the call stays"
        );
        assert!(
            temp_files(tmp_dir.path()).await.is_empty(),
            "the temp file is removed on failure"
        );
    }
}
