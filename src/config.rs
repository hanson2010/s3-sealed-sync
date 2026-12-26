//! Settings of this device, and its keys in the system's password store.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::crypto::Keys;
use crate::engine::exclusions::Exclusions;
use crate::entry::hex_bytes;
use crate::remote::{Access, cause};

const SERVICE: &str = "s3-sealed-sync";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Names this setup in the password store.
    pub id: String,
    pub folder: PathBuf,
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub device: String,
    /// The keys are in a file next to the settings, not in the password store.
    pub keys_in_file: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Secrets {
    pub access_key_id: String,
    pub secret_access_key: String,
    #[serde(with = "hex_bytes")]
    pub master: [u8; 32],
}

/// The folder for settings. S3_SEALED_SYNC_HOME overrides the usual place.
pub fn home() -> Result<PathBuf> {
    let variable = |name| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(home) = variable("S3_SEALED_SYNC_HOME") {
        return Ok(home);
    }
    let base = if cfg!(windows) {
        variable("APPDATA")
    } else {
        variable("XDG_CONFIG_HOME").or_else(|| Some(variable("HOME")?.join(".config")))
    };
    Ok(base
        .context("could not find the folder for settings")?
        .join("s3-sealed-sync"))
}

/// Replaces a file in one step. Only the user can read it.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let new = path.with_extension("new");
    let _ = fs::remove_file(&new);
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // On Windows the user's settings folder is private already.
    let mut file = options.open(&new)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(new, path)
}

/// What is not synced on this device. In a file of its own, so that it stays the same when
/// other settings are changed.
fn exclusions_file(home: &Path) -> PathBuf {
    home.join("exclusions.json")
}

/// Nothing is excluded if the file does not exist.
pub fn load_exclusions(home: &Path) -> Result<Exclusions> {
    match fs::read(exclusions_file(home)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Exclusions::default()),
        text => {
            let text = text.context("could not read the exclusions")?;
            serde_json::from_slice(&text)
                .context("exclusions.json in the folder for settings is damaged")
        }
    }
}

pub fn save_exclusions(home: &Path, exclusions: &Exclusions) -> Result<()> {
    let text = serde_json::to_vec_pretty(exclusions)?;
    write_private(&exclusions_file(home), &text).context("could not store the exclusions")
}

/// Stores the usual exclusions for a new setup, unless there are some already.
pub fn add_exclusions(home: &Path) -> Result<()> {
    if exclusions_file(home).exists() {
        return Ok(());
    }
    save_exclusions(home, &Exclusions::defaults())
}

impl Config {
    fn path(home: &Path) -> PathBuf {
        home.join("config.json")
    }

    pub fn exists(home: &Path) -> bool {
        Self::path(home).exists()
    }

    pub fn load(home: &Path) -> Result<Self> {
        let text = match fs::read(Self::path(home)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                bail!(
                    "this device is not set up yet. Start `s3-sealed-sync run` to do that on the web page"
                )
            }
            other => other.context("could not read the settings")?,
        };
        serde_json::from_slice(&text).context("the settings file is damaged")
    }

    /// Stores the secrets, then the settings.
    pub fn save(&self, home: &Path, secrets: &Secrets) -> Result<()> {
        fs::create_dir_all(home).context("could not create the folder for settings")?;
        let bytes = serde_json::to_vec(secrets)?;
        if self.keys_in_file {
            write_private(&home.join("keys.json"), &bytes).context("could not store the keys")?;
        } else {
            self.in_password_store(|entry| entry.set_secret(&bytes))
                .context(
                    "could not store the keys in the system's password store. To keep them in a \
                 file that only you can read, choose that instead (`--keys-in-file`)",
                )?;
        }
        let text = serde_json::to_vec_pretty(self)?;
        write_private(&Self::path(home), &text).context("could not store the settings")
    }

    pub fn secrets(&self, home: &Path) -> Result<Secrets> {
        let bytes = if self.keys_in_file {
            fs::read(home.join("keys.json")).context("could not read the keys")?
        } else {
            self.in_password_store(|entry| entry.get_secret())
                .context("could not read the keys from the system's password store")?
        };
        serde_json::from_slice(&bytes).context("the stored keys are damaged")
    }

    /// Removes the secrets of an earlier setup.
    pub fn forget_secrets(&self, home: &Path) -> Result<()> {
        if self.keys_in_file {
            fs::remove_file(home.join("keys.json"))?;
        } else {
            self.in_password_store(|entry| entry.delete_credential())?;
        }
        Ok(())
    }

    /// Whether storing the other setup replaces this one's secrets.
    pub fn has_same_place_for_secrets(&self, other: &Self) -> bool {
        match (self.keys_in_file, other.keys_in_file) {
            (true, true) => true,
            (false, false) => self.id == other.id,
            _ => false,
        }
    }

    /// Uses the password store on a thread of its own: on Linux it waits for another
    /// program, which is not possible on a thread that also runs other tasks.
    fn in_password_store<T: Send>(
        &self,
        work: impl FnOnce(&keyring::Entry) -> keyring::Result<T> + Send,
    ) -> Result<T> {
        std::thread::scope(|scope| {
            let thread = scope.spawn(|| work(&keyring::Entry::new(SERVICE, &self.id)?));
            let result = thread.join();
            result
                .map_err(|_| anyhow!("the password store failed"))?
                .map_err(|e| anyhow!("the system's password store is unavailable: {}", cause(&e)))
        })
    }

    pub fn access(&self, secrets: &Secrets) -> Access {
        Access {
            endpoint: self.endpoint.clone(),
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
            access_key_id: secrets.access_key_id.clone(),
            secret_access_key: secrets.secret_access_key.clone(),
        }
    }
}

impl Secrets {
    pub fn keys(&self) -> Keys {
        Keys::from_bytes(self.master)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::tests::TestFolder;

    fn round_trip(keys_in_file: bool) {
        let test = TestFolder::new();
        let home = test.0.join("settings");
        assert!(Config::load(&home).is_err());
        let id = crate::crypto::ContentsId::random().unwrap();
        let config = Config {
            id: format!("test-{}", crate::crypto::hex(&id.0)),
            folder: "x".into(),
            endpoint: "https://example.com".into(),
            bucket: "b".into(),
            prefix: "p/".into(),
            device: "pc".into(),
            keys_in_file,
        };
        let secrets = Secrets {
            access_key_id: "id".into(),
            secret_access_key: "s".repeat(64),
            master: [200; 32],
        };
        config.save(&home, &secrets).unwrap();
        config.save(&home, &secrets).unwrap();
        assert_eq!(Config::load(&home).unwrap(), config);
        assert!(config.secrets(&home).unwrap() == secrets);
        assert_eq!(home.join("keys.json").exists(), keys_in_file);
        config.forget_secrets(&home).unwrap();
        assert!(config.secrets(&home).is_err());
    }

    #[test]
    fn settings_come_back() {
        round_trip(true);
    }

    #[test]
    #[ignore = "writes to the real password store, then cleans up"]
    fn keys_come_back_from_the_password_store() {
        round_trip(false);
    }
}
