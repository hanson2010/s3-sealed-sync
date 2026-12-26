//! Reads and changes the synced folder.
//!
//! A local file is never overwritten or removed. It is moved to the folder `replaced`
//! inside the program's own folder, and new files only take free places. So an edit made at
//! the last moment cannot be lost.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use chrono::NaiveDate;
use sha2::{Digest, Sha256};

use crate::engine::exclusions::Exclusions;
use crate::engine::names::{self, OWN_FOLDER};
use crate::engine::rules::{FOLDER, Hash};
use crate::state::{Database, Stamp};

/// A hash is reused only if the file was already this old when it was read. Otherwise a
/// later change within the same tick of the file system's clock would go unnoticed.
const SETTLED: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalFile {
    pub stamp: Stamp,
    pub hash: Hash,
}

/// Stands for an empty folder.
const EMPTY_FOLDER: LocalFile = LocalFile {
    stamp: Stamp {
        size: 0,
        modified: 0,
    },
    hash: FOLDER,
};

#[derive(Debug, Default)]
pub struct Scan {
    /// Files, and empty folders under a path that ends with `/`.
    pub files: BTreeMap<String, LocalFile>,
    /// Files and folders whose state is not known. They must not be taken as deleted.
    unknown: HashSet<String>,
    /// Files left out because of their size.
    pub excluded: HashSet<String>,
    /// Things that are not synced, with the reason.
    pub skipped: Vec<(String, String)>,
}

impl Scan {
    pub fn is_unknown(&self, path: &str) -> bool {
        self.unknown.contains(path)
            || path
                .match_indices('/')
                .any(|(at, _)| self.unknown.contains(&path[..at]))
    }

    /// Leaves a file out that is just being changed.
    pub fn leave_out(&mut self, path: String) {
        self.files.remove(&path);
        self.unknown.insert(path);
    }

    fn skip(&mut self, path: String, reason: impl ToString) {
        self.skipped.push((path.clone(), reason.to_string()));
        self.unknown.insert(path);
    }
}

fn nanoseconds(time: SystemTime) -> i64 {
    let nanos = |d: Duration| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => nanos(after),
        Err(before) => -nanos(before.duration()),
    }
}

fn stamp(data: &Metadata) -> io::Result<Stamp> {
    Ok(Stamp {
        size: data.len(),
        modified: nanoseconds(data.modified()?),
    })
}

/// Copies `from` into `to` and returns the hash of what was copied.
fn hash_into(from: &mut impl Read, to: &mut impl Write) -> io::Result<Hash> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 128 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(hash.finalize().into()),
            Ok(n) => {
                hash.update(&buffer[..n]);
                to.write_all(&buffer[..n])?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The synced folder.
#[derive(Clone, Debug)]
pub struct Folder {
    root: PathBuf,
}

/// A temporary file, removed when dropped.
#[derive(Debug)]
pub struct Temporary(pub PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl Folder {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn full(&self, path: &str) -> PathBuf {
        let mut full = self.root.clone();
        full.extend(path.split('/'));
        full
    }

    pub fn own(&self) -> PathBuf {
        self.root.join(OWN_FOLDER)
    }

    pub fn database(&self) -> PathBuf {
        self.own().join("state.db")
    }

    /// Whether this is the folder that was set up. If not, a drive may have been removed,
    /// and missing files must not be taken as deleted.
    pub fn is_present(&self) -> bool {
        self.own().is_dir()
    }

    pub fn check_present(&self) -> Result<()> {
        ensure!(
            self.is_present(),
            "the synced folder is missing or was replaced by another one. If this is intended, \
             set it up again"
        );
        Ok(())
    }

    /// Removes copies of replaced files from before this day.
    pub fn remove_replaced(&self, before: NaiveDate) -> io::Result<()> {
        let days = match fs::read_dir(self.own().join("replaced")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            days => days?,
        };
        for day in days {
            let day = day?;
            let name = day.file_name();
            let date = name.to_str().and_then(|name| name.get(..10));
            let date = date.and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok());
            if date.is_some_and(|date| date < before) {
                fs::remove_dir_all(day.path())?;
            }
        }
        Ok(())
    }

    /// Allows only one sync at a time, until the result is dropped.
    pub fn lock(&self) -> Result<File> {
        let lock = File::create(self.own().join("lock"))?;
        match lock.try_lock() {
            Err(fs::TryLockError::WouldBlock) => bail!("another sync is running"),
            other => other?,
        }
        Ok(lock)
    }

    /// Creates the program's own folder.
    pub fn create_own(&self) -> io::Result<()> {
        fs::create_dir_all(self.own())?;
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const NO_WINDOW: u32 = 0x0800_0000;
            // Only cosmetic, so a failure does not matter.
            let _ = std::process::Command::new("attrib")
                .arg("+h")
                .arg(self.own())
                .creation_flags(NO_WINDOW)
                .status();
        }
        Ok(())
    }

    /// Removes what an interrupted sync left behind.
    pub fn clear_temporary(&self) -> io::Result<()> {
        let folder = self.own().join("tmp");
        match fs::remove_dir_all(&folder) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        fs::create_dir_all(folder)
    }

    pub fn temporary(&self) -> Temporary {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        Temporary(self.own().join("tmp").join(number.to_string()))
    }

    /// The file's current stamp, or None if there is nothing with this name.
    pub fn stamp(&self, path: &str) -> io::Result<Option<Stamp>> {
        match fs::symlink_metadata(self.full(path)) {
            Ok(data) => stamp(&data).map(Some),
            // NotADirectory: a parent folder is now a file.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Finds and hashes all files that are not excluded. Fails if the folder itself cannot be
    /// read.
    pub fn scan(&self, database: &Database, exclusions: &Exclusions) -> Result<Scan> {
        let mut scan = Scan::default();
        let mut found: Vec<(String, Stamp)> = Vec::new();
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            let entries = match fs::read_dir(self.full(&folder)) {
                Ok(entries) => entries,
                Err(e) if folder.is_empty() => {
                    return Err(e).context("could not read the synced folder");
                }
                Err(e) => {
                    scan.skip(folder, e);
                    continue;
                }
            };
            let (mut is_empty, mut has_synced) = (true, false);
            for entry in entries {
                is_empty = false;
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) if folder.is_empty() => {
                        return Err(e).context("could not read the synced folder");
                    }
                    Err(e) => {
                        scan.skip(folder.clone(), e);
                        break;
                    }
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    let shown = format!("{folder}/{}", name.to_string_lossy());
                    let reason = "the name is not valid Unicode";
                    scan.skipped.push((shown, reason.into()));
                    continue;
                };
                if folder.is_empty() && names::fold(name) == OWN_FOLDER {
                    continue;
                }
                let path = if folder.is_empty() {
                    name.to_owned()
                } else {
                    format!("{folder}/{name}")
                };
                // Does not follow links.
                let data = match fs::symlink_metadata(entry.path()) {
                    Ok(data) => data,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        scan.skip(path, e);
                        continue;
                    }
                };
                if exclusions.has_name(name, data.is_dir()) {
                    continue;
                }
                if data.is_file() && exclusions.has_size(data.len()) {
                    scan.excluded.insert(path);
                    continue;
                }
                has_synced |= data.is_dir() || data.is_file();
                if data.is_dir() {
                    folders.push(path);
                } else if data.is_file() {
                    match stamp(&data) {
                        Ok(stamp) => found.push((path, stamp)),
                        Err(e) => scan.skip(path, e),
                    }
                } else if data.is_symlink() {
                    scan.skip(path, "links are not synced");
                } else {
                    scan.skip(path, "not an ordinary file");
                }
            }
            if folder.is_empty() || has_synced {
                continue;
            }
            if is_empty {
                scan.files.insert(format!("{folder}/"), EMPTY_FOLDER);
            } else {
                // Holds only things that are not synced, so other devices see it as empty.
                scan.unknown.insert(format!("{folder}/"));
            }
        }
        self.hash_all(database, found, &mut scan)?;
        // The folder may have disappeared while it was read.
        self.check_present()?;
        Ok(scan)
    }

    fn hash_all(
        &self,
        database: &Database,
        found: Vec<(String, Stamp)>,
        scan: &mut Scan,
    ) -> Result<()> {
        let known = database.hashes()?;
        let next = AtomicUsize::new(0);
        let work = || {
            let mut done = Vec::new();
            while let Some((path, stamp)) = found.get(next.fetch_add(1, Ordering::Relaxed)) {
                let result = match known.get(path) {
                    Some((known, hash)) if known == stamp => Ok((*hash, true)),
                    _ => self.hash(path, *stamp),
                };
                done.push((path, *stamp, result));
            }
            done
        };
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get().min(8));
        let results: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().expect("hashing does not panic"))
                .collect()
        });
        let mut settled = Vec::new();
        for (path, stamp, result) in results {
            match result {
                Ok((hash, is_settled)) => {
                    scan.files.insert(path.clone(), LocalFile { stamp, hash });
                    if is_settled {
                        settled.push((path, stamp, hash));
                    }
                }
                // Deleted since it was found. The next sync will see that.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    scan.unknown.insert(path.clone());
                }
                Err(e) => scan.skip(path.clone(), e),
            }
        }
        database.set_hashes(settled.into_iter())
    }

    /// The file's hash, and whether it can be reused while the stamp stays the same.
    fn hash(&self, path: &str, expected: Stamp) -> io::Result<(Hash, bool)> {
        let started = SystemTime::now();
        let mut file = File::open(self.full(path))?;
        let hash = hash_into(&mut file, &mut io::sink())?;
        if self.stamp(path)? != Some(expected) {
            return Err(io::Error::other("the file is being changed"));
        }
        let age = nanoseconds(started).saturating_sub(expected.modified);
        Ok((hash, age > SETTLED.as_nanos() as i64))
    }

    /// Copies a file and returns the hash of the copy.
    pub fn copy(&self, path: &str, to: &Path) -> io::Result<Hash> {
        hash_into(&mut File::open(self.full(path))?, &mut File::create(to)?)
    }

    /// Moves a file out of the way: to `to`, or to the replaced files. Returns false, and
    /// leaves the file where it was, if it is no longer as expected.
    pub fn move_away(&self, path: &str, expected: Stamp, to: Option<&str>) -> Result<bool> {
        if self.stamp(path)? != Some(expected) {
            return Ok(false);
        }
        let from = self.full(path);
        let to = match to {
            Some(to) => self.full(to),
            None => self.place_for_replaced(path)?,
        };
        fs::rename(&from, &to).with_context(|| "the file may be open in another program")?;
        // It may have changed just before it was moved.
        if stamp(&fs::symlink_metadata(&to)?)? != expected {
            place(&to, &from).context("the file changed while it was being replaced")?;
            return Ok(false);
        }
        Ok(true)
    }

    fn place_for_replaced(&self, path: &str) -> io::Result<PathBuf> {
        let day = chrono::Local::now().format("%Y-%m-%d").to_string();
        for n in 1.. {
            let day = if n == 1 {
                day.clone()
            } else {
                format!("{day} ({n})")
            };
            let mut place = self.own().join("replaced").join(day);
            place.extend(path.split('/'));
            // Fails if part of the path is a file from an earlier replacement.
            let created = place.parent().map_or(Ok(()), fs::create_dir_all);
            if created.is_ok() && !place.try_exists()? {
                return Ok(place);
            }
            if n >= 10_000 {
                return Err(created.err().unwrap_or(io::ErrorKind::AlreadyExists.into()));
            }
        }
        unreachable!("the loop returns")
    }

    /// Moves a finished temporary file into the folder. Returns false if the place is taken.
    pub fn install(
        &self,
        temporary: &Temporary,
        path: &str,
        modified: i64,
        like: Option<fs::Permissions>,
    ) -> io::Result<bool> {
        let file = File::options().write(true).open(&temporary.0)?;
        let time = match u64::try_from(modified) {
            Ok(ms) => UNIX_EPOCH.checked_add(Duration::from_millis(ms)),
            Err(_) => UNIX_EPOCH.checked_sub(Duration::from_millis(modified.unsigned_abs())),
        };
        // The time is not worth failing for: file systems differ in what they can store.
        if let Some(time) = time {
            let _ = file.set_modified(time);
        }
        // Keeps scripts executable on Linux.
        #[cfg(unix)]
        if let Some(permissions) = like {
            file.set_permissions(permissions)?;
        }
        #[cfg(not(unix))]
        let _ = like;
        file.sync_all()?;
        drop(file);

        let to = self.full(path);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        match place(&temporary.0, &to) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn permissions(&self, path: &str) -> Option<fs::Permissions> {
        fs::metadata(self.full(path)).ok().map(|m| m.permissions())
    }

    pub fn is_empty_folder(&self, path: &str) -> io::Result<bool> {
        match fs::read_dir(self.full(path)) {
            Ok(mut entries) => Ok(entries.next().is_none()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    pub fn create_folder(&self, path: &str) -> io::Result<()> {
        fs::create_dir_all(self.full(path))
    }

    /// Removes the folders above a deleted file that are now empty, up to the first one
    /// that is to be kept. Given an empty folder's path, starts with that folder.
    pub fn remove_empty_parents(&self, path: &str, keep: impl Fn(&str) -> bool) {
        let mut path = path;
        while let Some(at) = path.rfind('/') {
            path = &path[..at];
            // Removing does nothing if the folder is not empty.
            if keep(path) || fs::remove_dir(self.full(path)).is_err() {
                break;
            }
        }
    }
}

/// Moves a file to a free place, and never replaces another file.
fn place(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => fs::remove_file(from),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        // The file system has no hard links, as on many USB drives.
        Err(_) if !to.try_exists()? => fs::rename(from, to),
        Err(_) => Err(io::ErrorKind::AlreadyExists.into()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A folder for one test, removed afterwards.
    pub struct TestFolder(pub PathBuf);

    impl TestFolder {
        pub fn new() -> Self {
            let id = crate::crypto::ContentsId::random().unwrap();
            let name = format!("s3-sealed-sync-test-{}", crate::crypto::hex(&id.0));
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestFolder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn setup() -> (TestFolder, Folder, Database) {
        let test = TestFolder::new();
        let folder = Folder::new(test.0.clone());
        folder.create_own().unwrap();
        folder.clear_temporary().unwrap();
        Database::create(&folder.database()).unwrap();
        let database = Database::open(&folder.database()).unwrap();
        (test, folder, database)
    }

    fn write(folder: &Folder, path: &str, text: &str) -> Stamp {
        let full = folder.full(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
        folder.stamp(path).unwrap().unwrap()
    }

    fn sha(text: &str) -> Hash {
        Sha256::digest(text).into()
    }

    #[test]
    fn scan_finds_files_and_leaves_out_its_own() {
        let (_test, folder, database) = setup();
        write(&folder, "a.txt", "one");
        write(&folder, "docs/深い/b.txt", "two");
        fs::create_dir(folder.full("empty")).unwrap();
        for _ in 0..2 {
            let scan = folder.scan(&database, &Exclusions::default()).unwrap();
            let found: Vec<_> = scan
                .files
                .iter()
                .map(|(p, f)| (p.as_str(), f.hash))
                .collect();
            assert_eq!(
                found,
                [
                    ("a.txt", sha("one")),
                    ("docs/深い/b.txt", sha("two")),
                    ("empty/", FOLDER)
                ]
            );
            assert_eq!(scan.skipped, []);
        }
        // The files are too new for their hashes to be reused.
        assert!(database.hashes().unwrap().is_empty());
    }

    #[test]
    fn hashes_are_reused_for_settled_files_only() {
        let (_test, folder, database) = setup();
        write(&folder, "a.txt", "one");
        let old = SystemTime::now() - Duration::from_secs(60);
        let file = File::options()
            .write(true)
            .open(folder.full("a.txt"))
            .unwrap();
        file.set_modified(old).unwrap();
        folder.scan(&database, &Exclusions::default()).unwrap();
        assert_eq!(database.hashes().unwrap()["a.txt"].1, sha("one"));

        // Same size, new time.
        write(&folder, "a.txt", "two");
        assert_eq!(
            folder
                .scan(&database, &Exclusions::default())
                .unwrap()
                .files["a.txt"]
                .hash,
            sha("two")
        );
    }

    #[test]
    fn a_missing_folder_is_an_error_not_a_mass_delete() {
        let (test, _, database) = setup();
        let missing = Folder::new(test.0.join("missing"));
        assert!(missing.scan(&database, &Exclusions::default()).is_err());
    }

    #[test]
    fn everything_below_an_unknown_folder_is_unknown() {
        let mut scan = Scan::default();
        scan.skip("a/b".into(), "no access");
        assert!(scan.is_unknown("a/b") && scan.is_unknown("a/b/c/d"));
        assert!(!scan.is_unknown("a") && !scan.is_unknown("a/bc"));
    }

    #[cfg(unix)]
    #[test]
    fn links_are_skipped() {
        let (_test, folder, database) = setup();
        write(&folder, "real/a.txt", "one");
        std::os::unix::fs::symlink(folder.full("real"), folder.full("link")).unwrap();
        let scan = folder.scan(&database, &Exclusions::default()).unwrap();
        assert_eq!(scan.files.len(), 1);
        assert!(scan.is_unknown("link/a.txt"));
    }

    #[test]
    fn a_changed_file_is_not_moved_away() {
        let (_test, folder, _) = setup();
        let stamp = write(&folder, "docs/a.txt", "one");
        write(&folder, "docs/a.txt", "longer");
        assert!(!folder.move_away("docs/a.txt", stamp, None).unwrap());
        assert_eq!(fs::read(folder.full("docs/a.txt")).unwrap(), b"longer");
    }

    #[test]
    fn replaced_files_are_kept() {
        let (_test, folder, _) = setup();
        for text in ["one", "two", "three"] {
            let stamp = write(&folder, "docs/a.txt", text);
            assert!(folder.move_away("docs/a.txt", stamp, None).unwrap());
        }
        // A folder's name where a file was replaced before.
        let stamp = write(&folder, "docs/a.txt/b", "four");
        assert!(folder.move_away("docs/a.txt/b", stamp, None).unwrap());

        let mut kept = Vec::new();
        for day in fs::read_dir(folder.own().join("replaced")).unwrap() {
            let file = day.unwrap().path().join("docs/a.txt");
            if file.is_file() {
                kept.push(fs::read_to_string(file).unwrap());
            }
        }
        kept.sort();
        assert_eq!(kept, ["one", "three", "two"]);
    }

    #[test]
    fn a_download_never_replaces_a_file() {
        let (_test, folder, _) = setup();
        write(&folder, "a.txt", "mine");
        let temporary = folder.temporary();
        fs::write(&temporary.0, "theirs").unwrap();
        assert!(!folder.install(&temporary, "a.txt", 0, None).unwrap());
        assert_eq!(fs::read(folder.full("a.txt")).unwrap(), b"mine");

        let time = 1_600_000_000_123;
        assert!(folder.install(&temporary, "new/b.txt", time, None).unwrap());
        assert_eq!(fs::read(folder.full("new/b.txt")).unwrap(), b"theirs");
        let stamp = folder.stamp("new/b.txt").unwrap().unwrap();
        assert_eq!(stamp.modified, time * 1_000_000);
        assert!(!temporary.0.exists());
    }

    #[test]
    fn empty_folders_are_removed_up_to_the_first_used_one() {
        let (_test, folder, _) = setup();
        write(&folder, "a/keep", "");
        fs::create_dir_all(folder.full("a/b/c")).unwrap();
        folder.remove_empty_parents("a/b/c/gone.txt", |_| false);
        assert!(!folder.full("a/b").exists() && folder.full("a/keep").exists());

        fs::create_dir_all(folder.full("a/b/c")).unwrap();
        folder.remove_empty_parents("a/b/c/", |path| path == "a/b");
        assert!(!folder.full("a/b/c").exists() && folder.full("a/b").exists());
    }

    #[test]
    fn old_replaced_files_are_removed() {
        let test = TestFolder::new();
        let folder = Folder::new(test.0.clone());
        let limit = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
        folder.remove_replaced(limit).unwrap();
        let replaced = folder.own().join("replaced");
        let days = ["2026-02-28", "2026-02-28 (2)", "2026-03-01", "other"];
        for day in days {
            fs::create_dir_all(replaced.join(day).join("a")).unwrap();
            fs::write(replaced.join(day).join("a/b"), "x").unwrap();
        }
        folder.remove_replaced(limit).unwrap();
        let left = days.map(|day| replaced.join(day).exists());
        assert_eq!(left, [false, false, true, true]);
    }
}
