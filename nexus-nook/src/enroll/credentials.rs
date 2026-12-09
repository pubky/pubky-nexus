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
}

impl Credentials {
    /// Opens the store in `data_dir`, making the directory and the Nook's key on the first start.
    pub fn open(data_dir: &Path) -> anyhow::Result<Self> {
        let dir = data_dir.join(GRANTS_DIR);
        fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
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
        Ok(Self { dir, key })
    }

    /// Stores `user`'s credential, replacing the one kept before.
    pub fn save(&self, user: &str, secret: &str) -> anyhow::Result<()> {
        check_user(user)?;
        write_private(&self.dir.join(user), &encrypt(secret.as_bytes(), &self.key))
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

/// Writes `bytes` to `path` readable by the Nook's OS user only, through a temporary file renamed into place, so a
/// crash leaves the old file or the new one.
fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&temporary)
        .with_context(|| format!("writing {}", temporary.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, path).with_context(|| format!("writing {}", path.display()))?;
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
