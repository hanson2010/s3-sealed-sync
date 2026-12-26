//! Carries out a sync: looks at both sides, asks the rules what to do, and does it.
//!
//! After changing entries, a device rewrites the object `marker`. As long as it stays the
//! same, the entries this device knows are still those in the bucket.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::spawn_blocking;
use tokio_util::io::SyncIoBridge;

use crate::config::load_exclusions;
use crate::crypto::{ContentsId, Keys};
use crate::engine::cleanup::{PERIODS, Periods, Time, is_usable};
use crate::engine::exclusions::Exclusions;
use crate::engine::names;
use crate::engine::rules::{
    self, Action, ETag, FOLDER, Hash, Local, Pause, Skipped, State, Synced,
};
use crate::entry::{Contents, Deleted, Entry};
use crate::files::{Folder, LocalFile, Scan};
use crate::remote::{Body, Expect, Remote, wait_to_retry};
use crate::state::Database;

mod clean;
mod trash;

pub use trash::Item;

/// Requests at the same time. Tiny files spend nearly all their time waiting for answers.
const PARALLEL: usize = 128;
/// Files over this size count as medium, because they need noticeable memory.
const SMALL: u64 = 64 * 1024;
/// Medium files moved at the same time.
const PARALLEL_MEDIUM: usize = 32;
/// Files up to this size are encrypted in memory, larger ones in a temporary file.
const IN_MEMORY: u64 = 1024 * 1024;
/// Larger files moved at the same time.
const PARALLEL_LARGE: usize = 4;
/// Providers accept 5 GiB in one request. This leaves room for what encryption adds.
const MAX_SIZE: u64 = 5_000_000_000;
/// How often to look again when files change during a sync.
const MAX_PASSES: usize = 5;
/// After this many failures in a row, the rest is not tried.
const GIVE_UP: usize = 20;

const MARKER: &str = "marker";
/// Noted before entries are changed, until the marker is rewritten.
const UNANNOUNCED: &str = "unannounced";

/// How long things take. Only tests use other values than [`Times::NORMAL`].
#[derive(Clone, Copy, Debug)]
pub struct Times {
    pub periods: Periods,
    /// Seconds between cleanups.
    pub clean_every: Time,
    /// How often to rewrite the marker during a long sync, and to look at it otherwise.
    pub poll: Duration,
    /// How often to list the whole bucket even if the marker is unchanged.
    pub list_all: Duration,
    /// How often to read the whole folder even if no change was noticed.
    pub rescan: Duration,
    /// How long a file must stay unchanged before it is synced.
    pub quiet: Duration,
    /// How long constant changes to some files may hold up the others.
    pub longest_wait: Duration,
}

impl Times {
    pub const NORMAL: Self = Self {
        periods: PERIODS,
        clean_every: 24 * 3600,
        poll: Duration::from_secs(60),
        list_all: Duration::from_secs(3600),
        rescan: Duration::from_secs(300),
        quiet: Duration::from_secs(2),
        longest_wait: Duration::from_secs(15),
    };

    /// Debug builds can run with days of a few seconds, for tests.
    pub fn current() -> Self {
        let day = std::env::var("S3_SEALED_SYNC_TEST_DAY").ok();
        match day.and_then(|d| d.parse().ok()) {
            Some(day) if cfg!(debug_assertions) => Self {
                periods: Periods {
                    keep_deleted: 3 * day,
                    keep_new: day,
                    keep_marked: 2 * day,
                },
                clean_every: day,
                poll: Duration::from_millis(500),
                list_all: Duration::from_secs(20),
                rescan: Duration::from_secs(5),
                quiet: Duration::from_millis(200),
                longest_wait: Duration::from_secs(1),
            },
            _ => Self::NORMAL,
        }
    }
}

/// How to sync.
#[derive(Clone, Copy, Default)]
pub struct Mode<'a> {
    /// Carry on where a pause would ask the user.
    pub confirmed: bool,
    /// Trust the marker instead of listing the whole bucket.
    pub quick: bool,
    /// Tells which paths are just being changed and must wait.
    pub busy: Option<&'a (dyn Fn() -> HashSet<String> + Sync)>,
}

/// What this device knows about the bucket since it last listed it.
struct Seen {
    marker: Option<ETag>,
    listed: Instant,
    /// Whether the known entries are certainly those the marker stands for.
    is_complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    Uploaded,
    Downloaded,
    Reused,
    DeletedHere,
    DeletedThere,
    Folder,
}

/// How many changed files a report names.
const NAMED: usize = 100;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Report {
    /// The first changed files.
    pub changes: Vec<(Change, String)>,
    pub uploaded: usize,
    pub downloaded: usize,
    /// Empty folders created, or removed, here or in the bucket.
    pub folders: usize,
    /// Renames and copies that needed no transfer.
    pub reused: usize,
    pub deleted_here: usize,
    pub deleted_there: usize,
    /// Names of the conflict copies made.
    pub conflicts: Vec<String>,
    /// Paths left out, with the reason.
    pub skipped: Vec<(String, String)>,
    pub failed: Vec<(String, String)>,
    pub pause: Option<Pause>,
    /// The user stopped the sync before it was finished.
    pub interrupted: bool,
}

impl Report {
    /// What was done, for the user.
    pub fn news(&self) -> Vec<String> {
        let empty_folders = match self.folders {
            1 => "empty folder added or removed",
            _ => "empty folders added or removed",
        };
        let counts = [
            (self.uploaded, "uploaded"),
            (self.downloaded, "downloaded"),
            (self.reused, "renamed or copied"),
            (self.deleted_here, "deleted here"),
            (self.deleted_there, "deleted in the bucket"),
            (self.folders, empty_folders),
        ];
        let counts: Vec<String> = counts
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, what)| format!("{n} {what}"))
            .collect();
        let mut lines = Vec::new();
        if !counts.is_empty() {
            lines.push(format!("Synced: {}.", counts.join(", ")));
        }
        lines.extend(
            self.conflicts.iter().map(|name| {
                format!("Changed on two devices. This device's version is now: {name}")
            }),
        );
        lines
    }

    /// What is not in sync, for the user.
    pub fn problems(&self) -> Vec<String> {
        let skipped = self.skipped.iter();
        let mut lines: Vec<String> = skipped
            .map(|(path, reason)| format!("Not synced: {path} ({reason})"))
            .collect();
        let failed = self.failed.iter();
        lines.extend(failed.map(|(path, reason)| format!("Failed: {path} ({reason})")));
        lines
    }

    /// What the user has to decide before anything is synced.
    pub fn question(&self) -> Option<String> {
        Some(match self.pause? {
            Pause::ManyDeletes { deletes, files } => {
                format!("This would delete {deletes} of {files} files.")
            }
            Pause::BucketEmptied { missing, files } => format!(
                "{missing} of {files} files have disappeared from the bucket \
                 without being deleted by a device. Continuing uploads them again."
            ),
        })
    }

    fn add(&mut self, change: Change, path: &str) {
        *match change {
            Change::Uploaded => &mut self.uploaded,
            Change::Downloaded => &mut self.downloaded,
            Change::Reused => &mut self.reused,
            Change::DeletedHere => &mut self.deleted_here,
            Change::DeletedThere => &mut self.deleted_there,
            Change::Folder => &mut self.folders,
        } += 1;
        if self.changes.len() < NAMED {
            self.changes.push((change, path.to_owned()));
        }
    }

    pub fn is_success(&self) -> bool {
        self.failed.is_empty() && self.pause.is_none() && !self.interrupted
    }
}

enum Outcome {
    Done,
    /// Something changed meanwhile, so look again.
    Changed,
}

/// The bucket as one pass sees it.
#[derive(Default)]
struct RemoteState {
    entries: HashMap<String, (ETag, Entry)>,
    /// Object names of entries that could not be read.
    unreadable: HashSet<String>,
    /// Contents due for removal, and since when.
    marked: HashMap<ContentsId, Time>,
    /// When entries were written, by path. Missing if not known.
    modified: HashMap<String, Time>,
}

pub struct Syncer {
    folder: Folder,
    remote: Remote,
    keys: Arc<Keys>,
    database: Database,
    device: String,
    medium: Semaphore,
    large: Semaphore,
    times: Times,
    parallel: usize,
    seen: Mutex<Option<Seen>>,
    unannounced: AtomicBool,
    last_marker: Mutex<Instant>,
    /// Set by others to end a sync early.
    stop: Arc<AtomicBool>,
    /// The folder for settings, which has the exclusions. Without it nothing is excluded.
    home: Option<PathBuf>,
    /// Held while this exists, so that only one sync runs per folder.
    _lock: File,
}

impl Syncer {
    pub fn open(folder: Folder, remote: Remote, keys: Keys, device: String) -> Result<Self> {
        folder.check_present()?;
        let lock = folder.lock()?;
        folder.clear_temporary()?;
        let database = Database::open(&folder.database())?;
        Ok(Self {
            unannounced: AtomicBool::new(database.note(UNANNOUNCED)?.is_some()),
            database,
            folder,
            remote,
            keys: Arc::new(keys),
            device,
            medium: Semaphore::new(PARALLEL_MEDIUM),
            large: Semaphore::new(PARALLEL_LARGE),
            times: Times::current(),
            parallel: PARALLEL,
            seen: Mutex::new(None),
            last_marker: Mutex::new(Instant::now()),
            stop: Arc::default(),
            home: None,
            _lock: lock,
        })
    }

    /// Changes how many small files are moved at the same time.
    pub fn set_parallel(&mut self, parallel: usize) {
        self.parallel = parallel;
    }

    /// Uses this flag to end a sync early. Files being moved are finished.
    pub fn set_stop(&mut self, stop: Arc<AtomicBool>) {
        self.stop = stop;
    }

    /// Uses the exclusions in this folder for settings. Every pass reads them again.
    pub fn set_home(&mut self, home: PathBuf) {
        self.home = Some(home);
    }

    /// Conflict copies that nobody has renamed or deleted yet.
    pub fn conflict_copies(&self) -> Result<Vec<String>> {
        self.database.conflict_copies()
    }

    pub fn folder(&self) -> &Folder {
        &self.folder
    }

    /// Syncs once, looking at everything.
    pub async fn sync(&self, confirmed: bool) -> Result<Report> {
        self.sync_with(Mode {
            confirmed,
            ..Mode::default()
        })
        .await
    }

    pub async fn sync_with(&self, mut mode: Mode<'_>) -> Result<Report> {
        let mut report = Report::default();
        for _ in 0..MAX_PASSES {
            report.skipped.clear();
            report.failed.clear();
            let again = self.pass(&mut report, mode).await?;
            if again || !report.failed.is_empty() {
                // Some writes were refused or may have been lost.
                if let Some(seen) = self.seen().as_mut() {
                    seen.is_complete = false;
                }
            }
            if self.stop.load(Ordering::Relaxed) {
                report.interrupted = again;
                break;
            }
            if !again {
                break;
            }
            mode.quick = false;
        }
        if let Err(e) = self.announce().await {
            let what = "telling the other devices about changes";
            report.failed.push((what.into(), format!("{e:#}")));
        }
        if report.is_success()
            && let Err(e) = self.clean_if_due().await
        {
            let what = "removing old data";
            report.failed.push((what.into(), format!("{e:#}")));
        }
        report.skipped.sort();
        report.failed.sort();
        Ok(report)
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, Option<Seen>> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the bucket may have changed, or should be told about changes.
    pub async fn is_due(&self) -> Result<bool> {
        let marker = self.remote.etag(MARKER).await?;
        let is_known = self.is_known(&marker);
        Ok(!is_known || self.unannounced.load(Ordering::Relaxed))
    }

    fn is_known(&self, marker: &Option<ETag>) -> bool {
        self.seen()
            .as_ref()
            .is_some_and(|s| s.marker == *marker && s.listed.elapsed() < self.times.list_all)
    }

    /// Rewrites the marker if entries were changed.
    async fn announce(&self) -> Result<()> {
        if !self.unannounced.load(Ordering::Relaxed) {
            return Ok(());
        }
        let known = self.seen().as_ref().map(|s| s.marker.clone());
        let content = || Ok::<_, crate::crypto::Error>(ContentsId::random()?.0.to_vec());
        let written = match &known {
            None => None,
            Some(marker) => {
                let expect = marker.as_deref().map_or(Expect::Absent, Expect::ETag);
                self.remote.put_if(MARKER, content()?, expect).await?
            }
        };
        match written {
            // Nobody else changed anything since, so this device still knows all entries.
            Some(etag) => {
                if let Some(seen) = self.seen().as_mut() {
                    seen.marker = Some(etag);
                }
            }
            // This device will find another marker than it knows, and list the bucket.
            None => self.remote.put(MARKER, Body::Bytes(content()?)).await?,
        }
        self.unannounced.store(false, Ordering::Relaxed);
        *self.last_marker.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.database.set_note(UNANNOUNCED, None)
    }

    /// The bucket's current state, without listing it if it is certainly known.
    async fn remote_state(&self, quick: bool) -> Result<RemoteState> {
        // First the marker. If entries change while they are listed, it changes afterwards.
        let marker = self.remote.etag(MARKER).await?;
        let is_complete = self.seen().as_ref().is_some_and(|s| s.is_complete);
        if quick && is_complete && self.is_known(&marker) {
            let known = self.database.entries()?.into_values();
            return Ok(RemoteState {
                entries: known.map(|e| (e.1.path.clone(), e)).collect(),
                marked: self.marks().await?,
                ..RemoteState::default()
            });
        }
        let state = self.list_remote().await?;
        *self.seen() = Some(Seen {
            marker,
            listed: Instant::now(),
            is_complete: state.unreadable.is_empty(),
        });
        Ok(state)
    }

    async fn marks(&self) -> Result<HashMap<ContentsId, Time>> {
        let marks = self.remote.list("x/").await?;
        Ok(marks
            .iter()
            .filter_map(|m| Some((ContentsId::from_mark_name(&m.name)?, m.modified)))
            .collect())
    }

    /// Returns whether another pass is needed.
    async fn pass(&self, report: &mut Report, mode: Mode<'_>) -> Result<bool> {
        let mut remote = self.remote_state(mode.quick).await?;
        self.check_unchecked(&mut remote, report).await?;
        let exclusions = match &self.home {
            Some(home) => load_exclusions(home)?,
            None => Exclusions::default(),
        };
        let scan = || self.folder.scan(&self.database, &exclusions);
        let mut scan = tokio::task::block_in_place(scan)?;
        for path in mode.busy.map(|busy| busy()).unwrap_or_default() {
            if !self.folder.full(&path).is_dir() {
                scan.leave_out(path);
            }
        }
        let states = self.states(&scan, &remote, &exclusions)?;
        let marked = remote.marked.keys().copied().collect();
        let plan = rules::plan(&states, &marked);

        report.skipped.extend(scan.skipped.iter().cloned());
        for (path, reason) in &plan.skipped {
            let reason = match reason {
                // Already in the list, unless the entry is the problem.
                Skipped::NotReady if scan.is_unknown(path) => continue,
                Skipped::NotReady => "its entry in the bucket cannot be read",
                Skipped::Name => "Windows or Linux cannot store this name",
                Skipped::Clash => "its name clashes with another file or folder",
            };
            report.skipped.push((path.clone(), reason.into()));
        }
        report.pause = plan.pause.filter(|_| !mode.confirmed);
        if report.pause.is_some() {
            return Ok(false);
        }

        let shared = Mutex::new(std::mem::take(report));
        let failures = AtomicUsize::new(0);
        let mut again = false;
        // Steps of one kind run together. The next kind waits, so that copies are made
        // before the files they are made from are deleted.
        for group in plan.steps.chunk_by(|a, b| kind(&a.1) == kind(&b.1)) {
            let mut outcomes = stream::iter(group)
                .map(|(path, action)| {
                    let step = Step {
                        syncer: self,
                        path,
                        local: scan.files.get(path),
                        remote: remote.entries.get(path),
                        entries: &remote.entries,
                        report: &shared,
                    };
                    let failures = &failures;
                    async move {
                        if self.stop.load(Ordering::Relaxed) {
                            return (path, Ok(Outcome::Changed));
                        }
                        if failures.load(Ordering::Relaxed) >= GIVE_UP {
                            return (path, Err(anyhow!("not tried after many failures")));
                        }
                        let result = step.carry_out(action).await;
                        match result {
                            Ok(_) => failures.store(0, Ordering::Relaxed),
                            Err(_) => _ = failures.fetch_add(1, Ordering::Relaxed),
                        }
                        (path, result)
                    }
                })
                .buffer_unordered(self.parallel);
            while let Some((path, result)) = outcomes.next().await {
                let last = *self.last_marker.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed() > self.times.poll {
                    // Others need not wait for the end. If it fails, it is tried again then.
                    *self.last_marker.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
                    let _ = self.announce().await;
                }
                match result {
                    Ok(Outcome::Done) => {}
                    Ok(Outcome::Changed) => again = true,
                    Err(e) => {
                        let mut report = shared.lock().expect("no step panics");
                        report.failed.push((path.clone(), format!("{e:#}")));
                    }
                }
            }
        }
        *report = shared.into_inner().expect("no step panics");
        Ok(again)
    }

    /// Lists the bucket and reads the entries that are new or changed.
    async fn list_remote(&self) -> Result<RemoteState> {
        let (entries, marked) = futures_util::try_join!(self.remote.list("f/"), self.marks())?;
        let mut known = self.database.entries()?;
        let mut state = RemoteState {
            marked,
            ..RemoteState::default()
        };
        let mut changed = Vec::new();
        for listed in entries {
            match known.remove(&listed.name) {
                Some((etag, entry)) if etag == listed.etag => {
                    state.modified.insert(entry.path.clone(), listed.modified);
                    state.entries.insert(entry.path.clone(), (etag, entry));
                }
                _ => changed.push(listed),
            }
        }
        for name in known.keys() {
            self.database.forget_entry(name)?;
        }
        let mut read = stream::iter(changed)
            .map(|listed| async {
                let object = self.remote.get_bytes(&listed.name).await;
                (listed, object)
            })
            .buffer_unordered(PARALLEL);
        while let Some((listed, object)) = read.next().await {
            let name = listed.name;
            let Some((bytes, etag)) = object? else {
                continue;
            };
            match Entry::open(&self.keys, &name, &bytes) {
                Some(entry) => {
                    if etag == listed.etag {
                        state.modified.insert(entry.path.clone(), listed.modified);
                    }
                    self.database.set_entry(&name, &etag, &entry)?;
                    state.entries.insert(entry.path.clone(), (etag, entry));
                }
                None => {
                    state.unreadable.insert(name);
                }
            }
        }
        Ok(state)
    }

    /// What is known about every file that is not excluded.
    fn states(
        &self,
        scan: &Scan,
        remote: &RemoteState,
        exclusions: &Exclusions,
    ) -> Result<BTreeMap<String, State>> {
        let mut synced = self.database.synced()?;
        let has_size = |path: &str| {
            let entry = remote.entries.get(path).map(|(_, entry)| entry);
            scan.excluded.contains(path)
                || entry.is_some_and(|e| {
                    e.deleted.is_none() && !names::is_folder(path) && exclusions.has_size(e.size)
                })
        };
        let paths: HashSet<&String> = scan
            .files
            .keys()
            .chain(remote.entries.keys())
            .chain(synced.keys())
            .collect();
        let (excluded, paths): (Vec<String>, Vec<String>) = paths
            .into_iter()
            .cloned()
            .partition(|path| exclusions.has_path(path) || has_size(path));
        for path in excluded {
            // What happens to an excluded file must not count as a delete once it is synced
            // again. Files at the limit of a size rule can go back and forth, so they are
            // only forgotten when they are gone on one side.
            let is_here = scan.excluded.contains(&path) || scan.files.contains_key(&path);
            let is_there = || {
                remote
                    .entries
                    .get(&path)
                    .is_some_and(|e| e.1.deleted.is_none())
            };
            let is_kept = !exclusions.has_path(&path) && is_here && is_there();
            if !is_kept && synced.contains_key(&path) {
                self.database.set_synced(&path, &Synced::Never)?;
            }
        }
        let state = |path: String| {
            let local = match scan.files.get(&path) {
                Some(file) => Local::File(file.hash),
                None if scan.is_unknown(&path) => Local::Unknown,
                None => Local::Absent,
            };
            let unreadable = !remote.unreadable.is_empty()
                && remote.unreadable.contains(&self.keys.entry_name(&path));
            let remote = match remote.entries.get(&path) {
                _ if unreadable => rules::Remote::Unknown,
                Some((etag, entry)) => entry.to_remote(etag),
                None => rules::Remote::Missing,
            };
            let synced = synced.remove(&path).unwrap_or(Synced::Never);
            let state = State {
                local,
                synced,
                remote,
            };
            (path, state)
        };
        Ok(paths.into_iter().map(state).collect())
    }

    /// Limits how many larger files are moved at the same time.
    async fn wait_for_turn(&self, size: u64) -> Result<Option<SemaphorePermit<'_>>> {
        Ok(match size {
            _ if size <= SMALL => None,
            _ if size <= IN_MEMORY => Some(self.medium.acquire().await?),
            _ => Some(self.large.acquire().await?),
        })
    }

    /// Encrypts and uploads a file's contents. None if the file no longer has this hash.
    async fn send_contents(
        &self,
        source: PathBuf,
        size: u64,
        hash: Hash,
    ) -> Result<Option<ContentsId>> {
        if size > MAX_SIZE {
            bail!("files over 5 GB are not supported");
        }
        let _permit = self.wait_for_turn(size).await?;
        let id = ContentsId::random()?;
        let keys = self.keys.clone();
        let temporary = (size > IN_MEMORY).then(|| self.folder.temporary());
        let path = temporary.as_ref().map(|t| t.0.clone());
        let (plain, body) = spawn_blocking(move || -> Result<_> {
            let mut file = File::open(source)?;
            Ok(match path {
                Some(path) => {
                    let mut output = BufWriter::new(File::create(&path)?);
                    let plain = keys.seal_contents(id, &mut file, &mut output)?;
                    output.flush()?;
                    (plain, Body::File(path))
                }
                None => {
                    let mut output = Vec::new();
                    let plain = keys.seal_contents(id, &mut file, &mut output)?;
                    (plain, Body::Bytes(output))
                }
            })
        })
        .await??;
        if plain.sha256 != hash {
            return Ok(None);
        }
        self.remote.put(&id.object_name(), body).await?;
        Ok(Some(id))
    }

    fn must_announce(&self) -> Result<()> {
        match self.unannounced.swap(true, Ordering::Relaxed) {
            true => Ok(()),
            false => self.database.set_note(UNANNOUNCED, Some("yes")),
        }
    }

    /// Writes an entry if the bucket is as expected.
    async fn write_object(&self, entry: &Entry, expect: Expect<'_>) -> Result<Option<ETag>> {
        self.must_announce()?;
        let name = self.keys.entry_name(&entry.path);
        let object = entry.seal(&self.keys)?;
        let written = self.remote.put_if(&name, object, expect).await;
        // Again, because the marker may have been rewritten since. Also after an error or a
        // refusal, which can hide a success.
        self.must_announce()?;
        let Some(etag) = written? else {
            return Ok(None);
        };
        self.database.set_entry(&name, &etag, entry)?;
        Ok(Some(etag))
    }

    /// Writes the entry of a file that is now the same here, and remembers that.
    async fn write_entry(&self, entry: &Entry, expect: Expect<'_>) -> Result<Option<ETag>> {
        let Some(etag) = self.write_object(entry, expect).await? else {
            return Ok(None);
        };
        let synced = match entry.deleted {
            Some(_) => Synced::Deleted { etag: etag.clone() },
            None => Synced::File {
                hash: entry.hash,
                etag: etag.clone(),
            },
        };
        self.database.set_synced(&entry.path, &synced)?;
        Ok(Some(etag))
    }

    /// Finishes checks that an interrupted sync could not make.
    async fn check_unchecked(&self, remote: &mut RemoteState, report: &mut Report) -> Result<()> {
        for (path, id) in self.database.unchecked()? {
            match self.check_reused(&path, id).await {
                Ok(()) => {
                    // The check may have written a new entry.
                    let known = self.database.entry(&self.keys.entry_name(&path))?;
                    if let Some(known) = known {
                        remote.entries.insert(path, known);
                    }
                }
                Err(e) => report.failed.push((path, format!("{e:#}"))),
            }
        }
        Ok(())
    }

    /// Makes sure that an entry just written does not point to contents that are about to
    /// be removed. See [`crate::engine::cleanup`].
    async fn check_reused(&self, path: &str, id: ContentsId) -> Result<()> {
        // The order matters.
        let marked = self.remote.exists(&id.mark_name()).await?;
        let exist = self.remote.exists(&id.object_name()).await?;
        if !is_usable(marked, exist) {
            let name = self.keys.entry_name(path);
            let current = self.remote.get_bytes(&name).await?;
            let entry = current.as_ref().and_then(|(object, etag)| {
                let entry = Entry::open(&self.keys, &name, object)?;
                let same = entry.deleted.is_none() && entry.contents_id() == Some(id);
                same.then_some((entry, etag))
            });
            // Otherwise someone else has changed the entry, and it is theirs to check.
            if let Some((mut entry, etag)) = entry {
                let new = self.send_again(&entry, id, exist).await?;
                entry.contents = Some(Contents(new.0));
                if let Some(new) = self.write_object(&entry, Expect::ETag(etag)).await? {
                    self.database.follow_entry(path, etag, &new)?;
                }
            }
        }
        self.database.remove_unchecked(path)
    }

    /// Uploads an entry's contents under a new ID, from the local file or else from the
    /// old contents.
    async fn send_again(&self, entry: &Entry, id: ContentsId, exist: bool) -> Result<ContentsId> {
        let local = self.folder.full(&entry.path);
        if local.is_file()
            && let Some(new) = self.send_contents(local, entry.size, entry.hash).await?
        {
            return Ok(new);
        }
        let temporary = self.folder.temporary();
        if !exist || !self.fetch(entry, id, temporary.0.clone()).await? {
            bail!("the contents are missing from the bucket, and this device has no copy");
        }
        self.send_contents(temporary.0.clone(), entry.size, entry.hash)
            .await?
            .context("the temporary copy was changed")
    }

    /// Downloads and decrypts contents. Returns false if they do not exist.
    async fn fetch(&self, entry: &Entry, id: ContentsId, to: PathBuf) -> Result<bool> {
        let _permit = self.wait_for_turn(entry.size).await?;
        let mut tries = 0;
        let plain = loop {
            let Some((body, _)) = self.remote.get(&id.object_name()).await? else {
                return Ok(false);
            };
            let mut input = Incoming {
                data: SyncIoBridge::new(body.into_async_read()),
                is_lost: false,
            };
            let (keys, to) = (self.keys.clone(), to.clone());
            let (result, is_lost) = spawn_blocking(move || {
                let open = || -> Result<_> {
                    let mut output = BufWriter::new(File::create(to)?);
                    let plain = keys.open_contents(id, &mut input, &mut output)?;
                    output.flush()?;
                    Ok(plain)
                };
                (open(), input.is_lost)
            })
            .await?;
            if !is_lost {
                break result?;
            }
            tries += 1;
            wait_to_retry(tries).await?;
        };
        if plain.sha256 != entry.hash {
            bail!("the contents in the bucket do not match the entry");
        }
        Ok(true)
    }
}

/// A download that notes when its connection is lost, to tell that from other errors.
struct Incoming<R> {
    data: R,
    is_lost: bool,
}

impl<R: Read> Read for Incoming<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let result = self.data.read(buffer);
        self.is_lost |= matches!(&result, Err(e) if e.kind() != io::ErrorKind::Interrupted);
        result
    }
}

fn kind(action: &Action) -> u8 {
    match action {
        Action::Nothing | Action::Wait | Action::Remember | Action::Upload { .. } => 0,
        Action::KeepBoth => 0,
        Action::Download { .. } => 1,
        Action::DeleteLocal | Action::DeleteRemote { .. } => 2,
    }
}

/// One file's part of a plan, with what was seen when the plan was made.
struct Step<'a> {
    syncer: &'a Syncer,
    path: &'a str,
    local: Option<&'a LocalFile>,
    remote: Option<&'a (ETag, Entry)>,
    /// All entries in the bucket.
    entries: &'a HashMap<String, (ETag, Entry)>,
    report: &'a Mutex<Report>,
}

impl Step<'_> {
    async fn carry_out(&self, action: &Action) -> Result<Outcome> {
        let Syncer {
            folder, database, ..
        } = self.syncer;
        match action {
            Action::Nothing | Action::Wait => Ok(Outcome::Done),
            Action::Remember => {
                database.set_synced(self.path, &self.seen_remote())?;
                Ok(Outcome::Done)
            }
            _ if names::is_folder(self.path) => self.folder(action).await,
            Action::Upload { replace, reuse } => self.upload(replace.as_deref(), *reuse).await,
            Action::Download { copy_from } => {
                self.download(copy_from.as_deref(), self.local, None).await
            }
            Action::KeepBoth => {
                let now = chrono::Local::now().format("%Y-%m-%d %H-%M-%S").to_string();
                let name = names::conflict_copy(self.path, &self.syncer.device, &now, |name| {
                    !matches!(folder.stamp(name), Ok(None))
                });
                self.download(None, self.local, Some(&name)).await?;
                // The copy is a new file, to be uploaded by the next pass.
                Ok(Outcome::Changed)
            }
            Action::DeleteLocal => {
                let local = self.local.context("there is no local file")?;
                if !folder.move_away(self.path, local.stamp, None)? {
                    return Ok(Outcome::Changed);
                }
                self.remove_empty_parents();
                database.set_synced(self.path, &self.seen_remote())?;
                self.count(|r| r.add(Change::DeletedHere, self.path));
                Ok(Outcome::Done)
            }
            Action::DeleteRemote { replace, moved_to } => {
                if folder.stamp(self.path)?.is_some() {
                    return Ok(Outcome::Changed);
                }
                folder.check_present()?;
                let (_, entry) = self.remote.context("there is no entry")?;
                let record = Entry {
                    device: self.syncer.device.clone(),
                    deleted: Some(Deleted {
                        moved_to: moved_to.clone(),
                    }),
                    ..entry.clone()
                };
                let written = self.syncer.write_entry(&record, Expect::ETag(replace));
                if written.await?.is_none() {
                    return Ok(Outcome::Changed);
                }
                self.count(|r| r.add(Change::DeletedThere, self.path));
                Ok(Outcome::Done)
            }
        }
    }

    /// Removes folders emptied by a delete, except those that are empty on purpose.
    fn remove_empty_parents(&self) {
        self.syncer.folder.remove_empty_parents(self.path, |path| {
            self.entries
                .get(&format!("{path}/"))
                .is_some_and(|(_, entry)| entry.deleted.is_none())
        });
    }

    /// Carries out a step for an empty folder. It has no contents, so all that can happen is
    /// that it comes or goes.
    async fn folder(&self, action: &Action) -> Result<Outcome> {
        let Syncer {
            folder, database, ..
        } = self.syncer;
        let is_empty = folder.is_empty_folder(self.path)?;
        folder.check_present()?;
        let entry = |deleted| Entry {
            path: self.path.to_owned(),
            hash: FOLDER,
            size: 0,
            modified: 0,
            device: self.syncer.device.clone(),
            contents: None,
            deleted,
        };
        let write = match action {
            Action::Upload { replace, .. } if is_empty => Some((entry(None), replace.as_deref())),
            Action::DeleteRemote { replace, .. } if !is_empty => {
                Some((entry(Some(Deleted::default())), Some(replace.as_str())))
            }
            Action::Download { .. } => {
                folder.create_folder(self.path)?;
                None
            }
            // Leaves the folder if it holds something by now.
            Action::DeleteLocal => {
                self.remove_empty_parents();
                None
            }
            _ => return Ok(Outcome::Changed),
        };
        match write {
            Some((entry, replace)) => {
                let expect = replace.map_or(Expect::Absent, Expect::ETag);
                if self.syncer.write_entry(&entry, expect).await?.is_none() {
                    return Ok(Outcome::Changed);
                }
            }
            None => database.set_synced(self.path, &self.seen_remote())?,
        }
        self.count(|r| r.add(Change::Folder, self.path));
        Ok(Outcome::Done)
    }

    fn count(&self, change: impl FnOnce(&mut Report)) {
        change(&mut self.report.lock().expect("no step panics"));
    }

    fn seen_remote(&self) -> Synced {
        match self.remote {
            None => Synced::Never,
            Some((etag, entry)) if entry.deleted.is_some() => {
                Synced::Deleted { etag: etag.clone() }
            }
            Some((etag, entry)) => Synced::File {
                hash: entry.hash,
                etag: etag.clone(),
            },
        }
    }

    async fn upload(&self, replace: Option<&str>, reuse: Option<ContentsId>) -> Result<Outcome> {
        let Syncer {
            folder, database, ..
        } = self.syncer;
        let local = self.local.context("there is no local file")?;
        if folder.stamp(self.path)? != Some(local.stamp) {
            return Ok(Outcome::Changed);
        }
        let sent = SystemTime::now();
        let id = match reuse {
            Some(id) => id,
            None => {
                let source = folder.full(self.path);
                let sent = self
                    .syncer
                    .send_contents(source, local.stamp.size, local.hash);
                match sent.await? {
                    Some(id) => id,
                    None => return Ok(Outcome::Changed),
                }
            }
        };
        let entry = Entry {
            path: self.path.to_owned(),
            hash: local.hash,
            size: local.stamp.size,
            modified: local.stamp.modified.div_euclid(1_000_000),
            device: self.syncer.device.clone(),
            contents: Some(Contents(id.0)),
            deleted: None,
        };
        // The computer may have slept since the upload, while others cleaned up.
        let is_old = || {
            let limit = Duration::from_secs(self.syncer.times.periods.keep_new / 2);
            reuse.is_some() || sent.elapsed().map_or(true, |age| age > limit)
        };
        if is_old() {
            // Before the write, in case the program is stopped right after it.
            database.add_unchecked(self.path, id)?;
        }
        let expect = replace.map_or(Expect::Absent, Expect::ETag);
        let written = self.syncer.write_entry(&entry, expect).await?;
        if is_old() {
            // Also after a refusal, which can hide a success.
            self.syncer.check_reused(self.path, id).await?;
        }
        if written.is_none() {
            return Ok(Outcome::Changed);
        }
        let change = match reuse {
            Some(_) => Change::Reused,
            None => Change::Uploaded,
        };
        self.count(|r| r.add(change, self.path));
        Ok(Outcome::Done)
    }

    /// Puts the bucket's version in place. The local version, if any, is moved to
    /// `keep_as`, or else to the replaced files.
    async fn download(
        &self,
        copy_from: Option<&str>,
        local: Option<&LocalFile>,
        keep_as: Option<&str>,
    ) -> Result<Outcome> {
        let Syncer {
            folder, database, ..
        } = self.syncer;
        let (_, entry) = self.remote.context("there is no entry")?;
        let id = entry.contents_id().context("the entry has no contents")?;

        let temporary = folder.temporary();
        // The other file may have changed or be gone. Then download after all.
        let copied = match copy_from {
            Some(from) => {
                let (folder, from) = (folder.clone(), from.to_owned());
                let to = temporary.0.clone();
                let hash = spawn_blocking(move || folder.copy(&from, &to)).await?;
                hash.ok() == Some(entry.hash)
            }
            None => false,
        };
        if !copied && !self.syncer.fetch(entry, id, temporary.0.clone()).await? {
            bail!("the contents are missing from the bucket");
        }

        // Not on this thread: waiting for the disk would hold up all other steps.
        let place = {
            let (folder, path) = (folder.clone(), self.path.to_owned());
            let (local, modified) = (local.copied(), entry.modified);
            let keep_as = keep_as.map(str::to_owned);
            move || -> Result<(bool, bool)> {
                let permissions = local.and_then(|_| folder.permissions(&path));
                if let Some(local) = local
                    && !folder.move_away(&path, local.stamp, keep_as.as_deref())?
                {
                    return Ok((false, false));
                }
                let installed = folder.install(&temporary, &path, modified, permissions)?;
                Ok((true, installed))
            }
        };
        let (moved, installed) = spawn_blocking(place).await??;
        if moved && let Some(name) = keep_as {
            self.count(|r| r.conflicts.push(name.to_owned()));
        }
        if !installed {
            return Ok(Outcome::Changed);
        }
        database.set_synced(self.path, &self.seen_remote())?;
        let change = match copied {
            true => Change::Reused,
            false => Change::Downloaded,
        };
        self.count(|r| r.add(change, self.path));
        Ok(Outcome::Done)
    }
}
