//! The users' grant credentials, kept in the Nook's data directory so a restart indexes them again without asking.
//!
//! Each user's credential is one file, `grants/<user>`, encrypted with the Nook's key (`nook.key`, 32 random bytes
//! made at the first start). Both are readable by the Nook's OS user only. Losing either means users enroll again;
//! their index folders are not touched.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use pubky_common::crypto::{decrypt, encrypt, random_bytes};
use tracing::warn;

const KEY_FILE: &str = "nook.key";
const GRANTS_DIR: &str = "grants";

/// The stored credentials, as exported grant secrets.
pub struct Credentials {
    dir: PathBuf,
    key: [u8; 32],
    /// Held by a save and by [`Credentials::delete_if_same`], so a check and the delete after it see no save between.
    writing: std::sync::Mutex<()>,
}

impl Credentials {
    /// Opens the store in `data_dir`, making the directory and the Nook's key on the first start.
    pub fn open(data_dir: &Path) -> anyhow::Result<Self> {
        let dir = data_dir.join(GRANTS_DIR);
        fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
        for folder in [data_dir, dir.as_path()] {
            for entry in fs::read_dir(folder)?.flatten() {
                if entry.file_name().to_string_lossy().ends_with(TEMPORARY) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let key_path = data_dir.join(KEY_FILE);
        let key = match fs::read(&key_path) {
            Ok(bytes) => bytes.try_into().map_err(|bytes: Vec<u8>| {
                anyhow::anyhow!(
                    "{} holds {} bytes, not a 32-byte key",
                    key_path.display(),
                    bytes.len()
                )
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let key = random_bytes::<32>();
                write_private(&key_path, &key)?;
                key
            }
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", key_path.display()))
            }
        };
        Ok(Self {
            dir,
            key,
            writing: std::sync::Mutex::new(()),
        })
    }

    /// Stores `user`'s credential, replacing the one kept before.
    pub fn save(&self, user: &str, secret: &str) -> anyhow::Result<()> {
        check_user(user)?;
        let _writing = self.writing();
        write_private(&self.dir.join(user), &encrypt(secret.as_bytes(), &self.key))
    }

    /// Deletes `user`'s credential only if it is still `secret`: one saved since, by a newer enrollment, stays.
    /// Returns whether it was deleted.
    pub fn delete_if_same(&self, user: &str, secret: &str) -> anyhow::Result<bool> {
        let _writing = self.writing();
        if self.load(user)?.as_deref() != Some(secret) {
            return Ok(false);
        }
        self.delete(user)?;
        Ok(true)
    }

    fn writing(&self) -> std::sync::MutexGuard<'_, ()> {
        self.writing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `user`'s stored credential, `None` when there is none.
    pub fn load(&self, user: &str) -> anyhow::Result<Option<String>> {
        check_user(user)?;
        let bytes = match fs::read(self.dir.join(user)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let plain = decrypt(&bytes, &self.key)?;
        Ok(Some(String::from_utf8(plain)?))
    }

    /// Forgets `user`'s credential; one that is not there is no error.
    pub fn delete(&self, user: &str) -> anyhow::Result<()> {
        check_user(user)?;
        match fs::remove_file(self.dir.join(user)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("deleting the credential of {user}"))
            }
            _ => Ok(()),
        }
    }

    /// Every stored credential, as (user, secret). One that cannot be read or decrypted is skipped with a warning
    /// and left in place.
    pub fn load_all(&self) -> anyhow::Result<Vec<(String, String)>> {
        let mut all = Vec::new();
        for entry in
            fs::read_dir(&self.dir).with_context(|| format!("listing {}", self.dir.display()))?
        {
            let entry = entry?;
            let Some(user) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if check_user(&user).is_err() {
                continue;
            }
            let secret = fs::read(entry.path())
                .map_err(anyhow::Error::from)
                .and_then(|bytes| decrypt(&bytes, &self.key).map_err(anyhow::Error::from))
                .and_then(|plain| String::from_utf8(plain).map_err(anyhow::Error::from));
            match secret {
                Ok(secret) => all.push((user, secret)),
                Err(error) => warn!(user, %error, "A stored credential cannot be read; skipped"),
            }
        }
        all.sort();
        Ok(all)
    }
}

/// A user is named by their key in z-base-32: 52 of `a-z 1-9`, so it is a plain file name.
fn check_user(user: &str) -> anyhow::Result<()> {
    if user.len() != 52
        || !user
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        bail!("{user:?} is not a user key");
    }
    Ok(())
}

/// Ends the name of a file being written, removed at open if a crash left it.
const TEMPORARY: &str = ".tmp";

/// Writes `bytes` to `path` readable by the Nook's OS user only, through a temporary file renamed into place, so a
/// crash leaves the old file or the new one. Each write has its own temporary file: two writes of one path at once
/// each rename a whole file, and the last one wins.
fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("a file name")?;
    let suffix: String = random_bytes::<8>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let temporary = path.with_file_name(format!("{name}.{suffix}{TEMPORARY}"));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temporary, path));
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("writing {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANN: &str = "8pinxxgqs41n4aididenw5apqp1urfmzdztr8jt4abrkdn435ewo";
    const BOB: &str = "o1gg96ewuojmopcjbz8895478wdtxtzzuxnfjjz8o8e77csa1ngo";

    fn data_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("nook-credentials-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn keeps_credentials_encrypted_across_opens() {
        let dir = data_dir("reopen");
        let store = Credentials::open(&dir).unwrap();
        store.save(ANN, "secret-of-ann").unwrap();
        store.save(BOB, "secret-of-bob").unwrap();
        store.save(BOB, "newer-secret-of-bob").unwrap();

        let on_disk = fs::read(dir.join(GRANTS_DIR).join(ANN)).unwrap();
        assert!(!on_disk
            .windows(b"secret-of-ann".len())
            .any(|w| w == b"secret-of-ann"));

        let again = Credentials::open(&dir).unwrap();
        assert_eq!(
            again.load_all().unwrap(),
            vec![
                (ANN.to_owned(), "secret-of-ann".to_owned()),
                (BOB.to_owned(), "newer-secret-of-bob".to_owned()),
            ]
        );
        again.delete(ANN).unwrap();
        again.delete(ANN).unwrap();
        assert_eq!(again.load_all().unwrap().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn saves_of_one_user_at_once_leave_one_whole_credential() {
        let dir = data_dir("concurrent");
        let store = std::sync::Arc::new(Credentials::open(&dir).unwrap());
        let secrets: Vec<String> = (0..16)
            .map(|n| format!("secret-{n}-{}", "x".repeat(4096)))
            .collect();
        std::thread::scope(|scope| {
            for secret in &secrets {
                let store = store.clone();
                scope.spawn(move || store.save(ANN, secret).unwrap());
            }
        });
        let loaded = store.load_all().unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(secrets.contains(&loaded[0].1));
        let left: Vec<_> = fs::read_dir(dir.join(GRANTS_DIR)).unwrap().collect();
        assert_eq!(left.len(), 1, "no temporary file is left");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_crashed_write_is_cleaned_at_open() {
        let dir = data_dir("crashed");
        Credentials::open(&dir)
            .unwrap()
            .save(ANN, "secret")
            .unwrap();
        let stale = dir
            .join(GRANTS_DIR)
            .join(format!("{ANN}.0011223344556677.tmp"));
        fs::write(&stale, b"half").unwrap();
        let store = Credentials::open(&dir).unwrap();
        assert!(!stale.exists());
        assert_eq!(store.load_all().unwrap().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_refused_credential_is_deleted_only_if_no_newer_one_was_saved() {
        let dir = data_dir("delete-if-same");
        let store = Credentials::open(&dir).unwrap();
        store.save(ANN, "old").unwrap();
        store.save(ANN, "new").unwrap();
        assert!(!store.delete_if_same(ANN, "old").unwrap());
        assert_eq!(store.load(ANN).unwrap().as_deref(), Some("new"));
        assert!(store.delete_if_same(ANN, "new").unwrap());
        assert_eq!(store.load(ANN).unwrap(), None);
        assert!(!store.delete_if_same(ANN, "new").unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn skips_a_credential_another_key_wrote() {
        let dir = data_dir("other-key");
        Credentials::open(&dir)
            .unwrap()
            .save(ANN, "secret")
            .unwrap();
        fs::write(dir.join(KEY_FILE), random_bytes::<32>()).unwrap();
        assert!(Credentials::open(&dir)
            .unwrap()
            .load_all()
            .unwrap()
            .is_empty());
        assert!(dir.join(GRANTS_DIR).join(ANN).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_a_name_that_is_not_a_user_key() {
        let dir = data_dir("names");
        let store = Credentials::open(&dir).unwrap();
        for bad in ["../nook.key", "", "nook.key", &ANN.to_uppercase()] {
            assert!(store.save(bad, "secret").is_err(), "{bad:?}");
            assert!(store.delete(bad).is_err(), "{bad:?}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn only_the_nooks_user_reads_the_key_and_credentials() {
        use std::os::unix::fs::PermissionsExt;
        let dir = data_dir("mode");
        Credentials::open(&dir)
            .unwrap()
            .save(ANN, "secret")
            .unwrap();
        for path in [dir.join(KEY_FILE), dir.join(GRANTS_DIR).join(ANN)] {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
