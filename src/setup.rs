//! Connects this device to a bucket for the first time.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::config::{self, Config, Secrets};
use crate::crypto::{Keys, hex};
use crate::files::Folder;
use crate::remote::{Access, Expect, Remote};
use crate::state::Database;
use crate::sync::Syncer;

/// The object that holds the encrypted master key.
const KEY_FILE: &str = "keyfile";

/// Where a bucket stands before setup.
pub enum Bucket {
    Empty,
    /// Another device has set it up. Holds the key file.
    InUse(Vec<u8>),
}

/// What the user enters.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Setup {
    pub folder: PathBuf,
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    /// Empty for the computer's name.
    pub device: String,
    /// Both keys can be empty to keep the present ones.
    pub access_key_id: String,
    pub secret_access_key: String,
    /// Not needed if the bucket stays the same.
    pub passphrase: String,
    pub keys_in_file: bool,
    /// What the user was told about the bucket. The setup fails if it is no longer true.
    pub expected: Option<BucketState>,
    /// Forget the present setup, even if the folder and the bucket stay the same.
    pub start_again: bool,
}

/// Leaves the secrets out.
impl std::fmt::Debug for Setup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Setup")
            .field("folder", &self.folder)
            .field("bucket", &self.bucket)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BucketState {
    /// The bucket of the present setup. No passphrase is needed.
    Same,
    /// A new passphrase is needed.
    New,
    /// The passphrase of the other devices is needed.
    InUse,
}

/// A checked setup that only needs to be stored.
pub struct Prepared {
    config: Config,
    secrets: Secrets,
    /// The present setup continues with other settings.
    is_continued: bool,
}

/// The present setup, as far as it can be read.
struct Present {
    config: Config,
    secrets: Secrets,
}

fn present(home: &Path) -> Option<Present> {
    let config = Config::load(home).ok()?;
    let secrets = config.secrets(home).ok()?;
    Some(Present { config, secrets })
}

impl Setup {
    /// Brings everything into its usual form. Fills in the present keys if there are none.
    fn complete(&mut self, present: Option<&Present>) -> Result<Access> {
        let trim = |text: &mut String| *text = text.trim().to_owned();
        for text in [
            &mut self.endpoint,
            &mut self.bucket,
            &mut self.prefix,
            &mut self.device,
            &mut self.access_key_id,
            &mut self.secret_access_key,
        ] {
            trim(text);
        }
        self.endpoint = self.endpoint.trim_end_matches('/').to_owned();
        if !self.endpoint.starts_with("https://") && !self.endpoint.starts_with("http://127.0.0.1:")
        {
            bail!("the endpoint must start with https://");
        }
        ensure!(!self.bucket.is_empty(), "the bucket has no name");
        self.prefix = match self.prefix.trim_matches('/') {
            "" => String::new(),
            prefix => format!("{prefix}/"),
        };
        if self.device.is_empty() {
            self.device = device_name();
        }
        if self.access_key_id.is_empty() && self.secret_access_key.is_empty() {
            // Not for another provider, which must not get them.
            let present = present.filter(|p| p.config.endpoint == self.endpoint);
            let present = present.context("the access key ID and secret access key are needed")?;
            self.access_key_id = present.secrets.access_key_id.clone();
            self.secret_access_key = present.secrets.secret_access_key.clone();
        }
        ensure!(
            !self.access_key_id.is_empty() && !self.secret_access_key.is_empty(),
            "one of the two keys is missing"
        );
        Ok(Access {
            endpoint: self.endpoint.clone(),
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
            access_key_id: self.access_key_id.clone(),
            secret_access_key: self.secret_access_key.clone(),
        })
    }

    fn check_folder(&self) -> Result<()> {
        ensure!(
            self.folder.is_absolute(),
            "enter the full path of the folder, such as {}",
            default_folder().display()
        );
        Ok(())
    }

    fn has_bucket_of(&self, present: &Present) -> bool {
        let config = &present.config;
        !self.start_again
            && (&self.endpoint, &self.bucket, &self.prefix)
                == (&config.endpoint, &config.bucket, &config.prefix)
    }

    /// Finds out what else the user has to enter.
    pub async fn inspect(mut self, home: &Path) -> Result<BucketState> {
        self.check_folder()?;
        let present = present(home);
        let remote = Remote::new(&self.complete(present.as_ref())?);
        let bucket = inspect(&remote).await?;
        Ok(self.state(&bucket, present.as_ref()))
    }

    fn state(&self, bucket: &Bucket, present: Option<&Present>) -> BucketState {
        match bucket {
            Bucket::Empty => BucketState::New,
            Bucket::InUse(_) if present.is_some_and(|p| self.has_bucket_of(p)) => BucketState::Same,
            Bucket::InUse(_) => BucketState::InUse,
        }
    }

    /// Does everything that needs the bucket. Changes nothing on this device, except that
    /// the folder is created.
    pub async fn prepare(mut self, home: &Path) -> Result<Prepared> {
        let present = present(home);
        let access = self.complete(present.as_ref())?;
        self.check_folder()?;
        let folder = prepare_folder(&self.folder, home)?;
        let remote = Remote::new(&access);
        let bucket = inspect(&remote).await?;
        let state = self.state(&bucket, present.as_ref());
        if self.expected.is_some_and(|expected| expected != state) {
            bail!("the bucket has changed since it was checked. Check it again");
        }
        let (master, is_continued) = match (&present, state) {
            (Some(present), BucketState::Same) => {
                check_conditional_writes(&remote).await?;
                let database = Folder::new(folder.clone()).database();
                let is_continued = folder == present.config.folder && database.is_file();
                (present.secrets.master, is_continued)
            }
            _ => {
                ensure!(!self.passphrase.is_empty(), "the passphrase is needed");
                let keys = keys(&remote, bucket, &self.passphrase).await?;
                (keys.to_bytes(), false)
            }
        };
        let id = match &present {
            Some(present) if is_continued => present.config.id.clone(),
            _ => new_id()?,
        };
        Ok(Prepared {
            config: Config {
                id,
                folder,
                endpoint: access.endpoint,
                bucket: access.bucket,
                prefix: access.prefix,
                device: self.device,
                keys_in_file: self.keys_in_file,
            },
            secrets: Secrets {
                access_key_id: access.access_key_id,
                secret_access_key: access.secret_access_key,
                master,
            },
            is_continued,
        })
    }
}

/// The computer's name.
pub fn device_name() -> String {
    let from_variable = std::env::var("COMPUTERNAME").ok();
    from_variable
        .or_else(|| fs::read_to_string("/etc/hostname").ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "device".into())
}

/// A suggestion for the folder to sync.
pub fn default_folder() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    PathBuf::from(home.unwrap_or_default()).join("s3-sealed-sync")
}

/// Opens the present setup for syncing.
pub fn open(home: &Path) -> Result<Syncer> {
    let config = Config::load(home)?;
    let secrets = config.secrets(home)?;
    let remote = Remote::new(&config.access(&secrets));
    let mut syncer = Syncer::open(
        Folder::new(config.folder),
        remote,
        secrets.keys(),
        config.device,
    )?;
    syncer.set_home(home.to_owned());
    Ok(syncer)
}

pub async fn inspect(remote: &Remote) -> Result<Bucket> {
    if let Some((key_file, _)) = remote.get_bytes(KEY_FILE).await? {
        return Ok(Bucket::InUse(key_file));
    }
    if !remote.is_empty().await? {
        bail!(
            "the bucket (or prefix) already holds other files. Use an empty bucket or an \
             unused prefix"
        );
    }
    Ok(Bucket::Empty)
}

/// Creates the bucket's keys, or opens them with the passphrase.
pub async fn keys(remote: &Remote, bucket: Bucket, passphrase: &str) -> Result<Keys> {
    let passphrase = passphrase.to_owned();
    let (keys, key_file) = tokio::task::spawn_blocking(move || -> Result<_> {
        Ok(match bucket {
            Bucket::InUse(file) => (Keys::open_key_file(&file, &passphrase)?, None),
            Bucket::Empty => {
                let keys = Keys::generate()?;
                let file = keys.seal_key_file(&passphrase)?;
                (keys, Some(file))
            }
        })
    })
    .await??;
    if let Some(file) = &key_file {
        let written = remote
            .put_if(KEY_FILE, file.clone(), Expect::Absent)
            .await?;
        // A refusal can hide a success whose answer was lost.
        if written.is_none()
            && remote.get_bytes(KEY_FILE).await?.map(|f| f.0).as_ref() != Some(file)
        {
            bail!("another device set up this bucket at the same moment. Please try again");
        }
    }
    check_conditional_writes(remote).await?;
    Ok(keys)
}

/// Refuses providers that ignore the conditions of a write. With them, two devices could
/// overwrite each other's changes unnoticed.
async fn check_conditional_writes(remote: &Remote) -> Result<()> {
    let (file, _) = remote
        .get_bytes(KEY_FILE)
        .await?
        .context("the key file disappeared from the bucket")?;
    // Harmless if the condition is ignored: the object would not change.
    if remote
        .put_if(KEY_FILE, file, Expect::Absent)
        .await?
        .is_some()
    {
        bail!(
            "this storage provider does not support conditional writes, which are needed to \
             sync several devices safely"
        );
    }
    Ok(())
}

impl Prepared {
    /// Stores the settings. Unless the present setup continues, its sync state is
    /// discarded; no file is changed. No sync may be running.
    pub fn store(self, home: &Path) -> Result<Config> {
        let Self {
            config,
            secrets,
            is_continued,
        } = self;
        let earlier = Config::load(home).ok();
        let folder = Folder::new(config.folder.clone());
        if !is_continued {
            folder
                .create_own()
                .context("could not write to the folder")?;
            let _lock = folder.lock()?;
            Database::create(&folder.database())?;
        }
        if !Config::exists(home) {
            config::add_exclusions(home)?;
        }
        config.save(home, &secrets)?;
        if let Some(earlier) = earlier
            && !earlier.has_same_place_for_secrets(&config)
        {
            // Not worth failing for: the new setup is complete.
            let _ = earlier.forget_secrets(home);
        }
        Ok(config)
    }
}

fn new_id() -> Result<String> {
    Ok(hex(&crate::crypto::ContentsId::random()?.0))
}

/// Creates the folder if needed and returns its full path.
fn prepare_folder(folder: &Path, home: &Path) -> Result<PathBuf> {
    fs::create_dir_all(folder).context("could not create the folder")?;
    let full = fs::canonicalize(folder)?;
    // It must exist to compare the paths without links.
    fs::create_dir_all(home).context("could not create the folder for settings")?;
    if fs::canonicalize(home)?.starts_with(&full) {
        bail!("the folder contains this program's settings, which must not be synced");
    }
    // Windows returns the `\\?\` form, which other programs do not understand.
    let text = full.to_string_lossy();
    let full = match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.into(),
        _ => full,
    };
    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn present() -> Present {
        Present {
            config: Config {
                id: "1".into(),
                folder: "/a".into(),
                endpoint: "https://one.example".into(),
                bucket: "b".into(),
                prefix: "p/".into(),
                device: "pc".into(),
                keys_in_file: true,
            },
            secrets: Secrets {
                access_key_id: "id".into(),
                secret_access_key: "secret".into(),
                master: [1; 32],
            },
        }
    }

    fn setup() -> Setup {
        Setup {
            endpoint: " https://one.example/ ".into(),
            bucket: " b".into(),
            prefix: "/p".into(),
            ..Setup::default()
        }
    }

    #[test]
    fn present_keys_stay_with_their_provider() {
        let present = present();
        let mut same = setup();
        assert_eq!(same.complete(Some(&present)).unwrap().access_key_id, "id");
        assert!(same.has_bucket_of(&present));
        assert!(setup().complete(None).is_err());

        let mut other = setup();
        other.endpoint = "https://two.example".into();
        assert!(other.complete(Some(&present)).is_err());
        other.access_key_id = "x".into();
        assert!(other.complete(Some(&present)).is_err());
        other.secret_access_key = "y".into();
        assert_eq!(other.complete(Some(&present)).unwrap().access_key_id, "x");
        assert!(!other.has_bucket_of(&present));

        let mut plain = setup();
        plain.endpoint = "http://one.example".into();
        assert!(plain.complete(Some(&present)).is_err());
    }

    #[test]
    fn the_folder_cannot_contain_the_settings() {
        let base = crate::files::tests::TestFolder::new();
        let home = base.0.join("settings/program");
        assert!(prepare_folder(&base.0, &home).is_err());
        assert!(prepare_folder(&home, &home).is_err());
        let folder = prepare_folder(&base.0.join("files"), &home).unwrap();
        assert!(folder.is_dir() && !folder.starts_with(r"\\?\"));
    }

    #[test]
    fn secrets_are_not_printed() {
        let setup = Setup {
            passphrase: "hidden".into(),
            secret_access_key: "hidden".into(),
            access_key_id: "hidden".into(),
            ..setup()
        };
        assert!(!format!("{setup:?}").contains("hidden"));
    }
}
