//! Keeps the folder in sync in the background.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::{Instant, sleep, sleep_until};

use crate::config::{self, Config};
use crate::control::{Answer, Caller, Event, Request, Server, Settings, Status, ask};
use crate::engine::exclusions::Exclusions;
use crate::service;
use crate::setup::{self, Prepared, Setup};
use crate::sync::{Change, Mode, Report, Syncer, Times};
use crate::watch::{Changes, watch};
use crate::web;

/// Longest time between tries while something fails.
const LONGEST_RETRY: Duration = Duration::from_secs(15 * 60);
/// How soon to look again for a missing folder, or for the end of another sync.
const REOPEN: Duration = Duration::from_secs(10);

type Reply = oneshot::Sender<Answer>;

enum Job {
    Ask(Box<Request>, Reply),
    /// Needs the present sync to end first.
    Store(Box<Prepared>, Reply),
}

/// How many events the web page shows.
const EVENTS: usize = 100;
const LARGEST_LOG: u64 = 1024 * 1024;

struct Shared {
    home: PathBuf,
    /// Write to the log file instead of the console.
    in_background: bool,
    status: Mutex<Status>,
    /// Problems already printed.
    printed: Mutex<HashSet<String>>,
    /// Ends the current sync early.
    stop: Arc<AtomicBool>,
    pause_changed: Notify,
    /// Look at the whole folder next.
    rescan: AtomicBool,
    quit: Notify,
    /// How to end after `quit`.
    end: Mutex<End>,
    setting_up: tokio::sync::Mutex<()>,
    /// Not set if the page cannot be served.
    page: OnceLock<Arc<web::Access>>,
}

/// Adds a line to the log file next to the settings. The last file is kept when it gets
/// too large.
pub fn write_log(home: &Path, line: &str) {
    let path = home.join("run.log");
    if fs::metadata(&path).is_ok_and(|data| data.len() > LARGEST_LOG) {
        let _ = fs::rename(&path, home.join("run.old.log"));
    }
    let file = fs::File::options().create(true).append(true).open(path);
    // A log is not worth failing for.
    if let Ok(mut file) = file {
        let _ = file.write_all(format!("{}  {line}\n", now()).as_bytes());
    }
}

fn now() -> impl std::fmt::Display {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
}

/// Everything the user can do with the running program: from the command line, the web
/// page or the tray icon.
#[derive(Clone)]
pub struct Commands {
    shared: Arc<Shared>,
    jobs: mpsc::Sender<Job>,
}

impl Commands {
    pub fn status(&self) -> Status {
        self.shared.status().clone()
    }

    pub fn log(&self, line: &str) {
        self.shared.print(line);
    }

    pub fn quit(&self) {
        self.shared.quit.notify_one();
    }

    /// Opens the web page in the browser.
    pub fn open_page(&self) {
        let opened = self.link().and_then(|link| crate::browser::open(&link));
        if let Err(e) = opened {
            self.log(&format!("Cannot open the web page: {e:#}"));
        }
    }

    fn link(&self) -> Result<String> {
        let page = self.shared.page.get();
        page.context("the web page is not available")?.link()
    }

    pub async fn carry_out(&self, request: Request) -> Answer {
        let done = |result: Result<()>| result.map(|()| Answer::Done);
        let result = match request {
            Request::Status => Ok(Answer::Status(self.status())),
            Request::Pause => done(self.shared.pause(true)),
            Request::Resume => done(self.shared.pause(false)),
            Request::Open => self.link().map(Answer::Page),
            Request::Quit => {
                self.quit();
                Ok(Answer::Done)
            }
            Request::Settings => self.settings().map(Answer::Settings),
            Request::StartAtLogin(true) => {
                service::install().map(|()| self.to_background(End::Moves { with_page: true }))
            }
            Request::StartAtLogin(false) => done(service::uninstall()),
            Request::ToBackground => Ok(self.to_background(End::Moves { with_page: false })),
            Request::Exclusions => {
                config::load_exclusions(&self.shared.home).map(|current| Answer::Exclusions {
                    current,
                    defaults: Exclusions::defaults(),
                })
            }
            Request::SetExclusions(exclusions) => done(self.shared.exclude(exclusions)),
            Request::Inspect(setup) => {
                let state = setup.inspect(&self.shared.home).await;
                state.map(Answer::Bucket)
            }
            Request::SetUp(setup) => self.set_up(setup).await,
            request => {
                self.wait_for(|reply| Job::Ask(Box::new(request), reply), || {})
                    .await
            }
        };
        result.unwrap_or_else(|e| Answer::Error(format!("{e:#}")))
    }

    /// Ends this program if it would end with its terminal. The caller of [`run`] then starts
    /// another one in the background.
    fn to_background(&self, end: End) -> Answer {
        if self.shared.in_background || service::is_service() {
            return Answer::Done;
        }
        *self.shared.end.lock().unwrap_or_else(|e| e.into_inner()) = end;
        let commands = self.clone();
        tokio::spawn(async move {
            // The answer goes first.
            sleep(Duration::from_millis(500)).await;
            commands.quit();
        });
        Answer::Moves
    }

    /// Hands over a job, and waits for the answer.
    async fn wait_for(&self, job: impl FnOnce(Reply) -> Job, then: impl Fn()) -> Result<Answer> {
        let (reply, answer) = oneshot::channel();
        let sent = self.jobs.send(job(reply)).await;
        then();
        match (sent, answer.await) {
            (Ok(()), Ok(answer)) => Ok(answer),
            _ => Err(anyhow!("the running program has ended")),
        }
    }

    async fn set_up(&self, setup: Setup) -> Result<Answer> {
        // One at a time.
        let _turn = self.shared.setting_up.lock().await;
        let prepared = setup.prepare(&self.shared.home).await?;
        // Ends a running sync early, but only once the job is waiting to be next.
        let stop = || self.shared.stop.store(true, Ordering::SeqCst);
        self.wait_for(|reply| Job::Store(Box::new(prepared), reply), stop)
            .await
    }

    /// The present settings, or suggestions for the setup.
    fn settings(&self) -> Result<Settings> {
        let home = &self.shared.home;
        let starts_at_login = service::is_installed();
        if !Config::exists(home) {
            return Ok(Settings {
                folder: setup::default_folder(),
                endpoint: String::new(),
                bucket: String::new(),
                prefix: String::new(),
                device: setup::device_name(),
                keys_in_file: false,
                starts_at_login,
            });
        }
        let config = Config::load(home)?;
        Ok(Settings {
            folder: config.folder,
            endpoint: config.endpoint,
            bucket: config.bucket,
            prefix: config.prefix,
            device: config.device,
            keys_in_file: config.keys_in_file,
            starts_at_login,
        })
    }

    #[cfg(test)]
    pub fn for_tests() -> Self {
        let shared = Shared::new(Path::new("."), false);
        Self {
            shared: Arc::new(shared),
            jobs: mpsc::channel(1).0,
        }
    }
}

fn pause_file(home: &Path) -> PathBuf {
    home.join("paused")
}

pub fn is_paused(home: &Path) -> bool {
    pause_file(home).exists()
}

/// Pauses or resumes background syncing. Stays that way after a restart.
pub fn set_paused(home: &Path, paused: bool) -> Result<()> {
    if paused {
        fs::write(pause_file(home), "")?;
    } else if is_paused(home) {
        fs::remove_file(pause_file(home))?;
    }
    Ok(())
}

impl Shared {
    fn new(home: &Path, in_background: bool) -> Self {
        Self {
            home: home.to_owned(),
            in_background,
            status: Mutex::new(Status {
                is_paused: is_paused(home),
                ..Status::default()
            }),
            printed: Mutex::default(),
            stop: Arc::default(),
            pause_changed: Notify::new(),
            rescan: AtomicBool::new(false),
            quit: Notify::new(),
            end: Mutex::new(End::Stopped),
            setting_up: tokio::sync::Mutex::default(),
            page: OnceLock::new(),
        }
    }

    fn print(&self, line: &str) {
        self.tell(line, Vec::new());
    }

    /// Prints or logs a line, and shows it on the web page.
    fn tell(&self, line: &str, changes: Vec<(Change, String)>) {
        if self.in_background {
            write_log(&self.home, line);
        } else {
            // Nobody may be listening, which is fine.
            let _ = writeln!(std::io::stdout().lock(), "{}  {line}", now());
        }
        let activity = &mut self.status().activity;
        activity.push_back(Event {
            time: chrono::Utc::now().timestamp(),
            text: line.to_owned(),
            changes,
        });
        if activity.len() > EVENTS {
            activity.pop_front();
        }
    }

    fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_paused(&self) -> bool {
        self.status().is_paused
    }

    fn pause(&self, paused: bool) -> Result<()> {
        set_paused(&self.home, paused)?;
        let was_paused = std::mem::replace(&mut self.status().is_paused, paused);
        if paused {
            // After the status, so that no new sync starts.
            self.stop.store(true, Ordering::SeqCst);
        }
        if was_paused != paused {
            self.print(if paused { "Paused." } else { "Resumed." });
        }
        self.pause_changed.notify_one();
        Ok(())
    }

    /// Stores what is not synced, and has the next sync start soon.
    fn exclude(&self, exclusions: Exclusions) -> Result<()> {
        let exclusions = exclusions.check()?;
        if config::load_exclusions(&self.home).is_ok_and(|present| present == exclusions) {
            return Ok(());
        }
        config::save_exclusions(&self.home, &exclusions)?;
        self.print("The exclusions were changed.");
        self.rescan.store(true, Ordering::SeqCst);
        // Ends a sync that still uses the old ones.
        self.stop.store(true, Ordering::SeqCst);
        self.pause_changed.notify_one();
        Ok(())
    }

    /// Forgets what belongs to an earlier setup.
    fn forget(&self) {
        let mut status = self.status();
        *status = Status {
            is_paused: status.is_paused,
            activity: std::mem::take(&mut status.activity),
            ..Status::default()
        };
        drop(status);
        self.printed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.print("The settings were changed.");
    }

    /// Notes what stops all syncing, or None if nothing does.
    fn set_error(&self, error: Option<String>) {
        if self.status().error == error {
            return;
        }
        match &error {
            Some(error) => self.print(&format!("Cannot sync: {error}")),
            None => self.print("Syncing works again."),
        }
        self.status().error = error;
    }

    fn note(&self, report: &Report, conflicts: Vec<String>) {
        let mut changes = report.changes.clone();
        for line in report.news() {
            // The first line has the numbers of changed files.
            self.tell(&line, std::mem::take(&mut changes));
        }
        let problems = report.problems();
        let question = report.question();
        let decision = question.as_ref().map(|q| format!("Waiting for you: {q}"));
        let lines: HashSet<String> = problems.iter().chain(&decision).cloned().collect();
        let mut printed = self.printed.lock().unwrap_or_else(|e| e.into_inner());
        for line in problems.iter().chain(&decision) {
            if !printed.contains(line) {
                self.print(line);
            }
        }
        *printed = lines;
        let mut status = self.status();
        status.problems = problems;
        status.question = question;
        status.conflicts = conflicts;
        if report.is_success() {
            status.last_sync = Some(chrono::Utc::now().timestamp());
        }
    }
}

/// How to run.
#[derive(Clone, Copy)]
pub struct Options {
    /// Without a console: writes to a log file.
    pub in_background: bool,
    /// Show the tray icon.
    pub has_tray: bool,
}

/// Why [`run`] ended.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum End {
    Stopped,
    /// It should go on in the background, and show its web page if asked on the page.
    Moves {
        with_page: bool,
    },
}

/// Makes sure that only one `run` uses these settings, until the result is dropped. None if
/// there is one already.
pub async fn only_one(home: &Path) -> Result<Option<File>> {
    fs::create_dir_all(home).context("could not create the folder for settings")?;
    let lock = File::create(home.join("run.lock")).context("could not write run.lock")?;
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if ask(home, Request::Status).await?.is_some() {
            return Ok(None);
        }
        // The other one may only just have started, or be about to end.
        match lock.try_lock() {
            Ok(()) => return Ok(Some(lock)),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < until => {
                sleep(Duration::from_millis(200)).await;
            }
            Err(fs::TryLockError::WouldBlock) => {
                bail!("it is already running, but does not answer")
            }
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

/// Runs until the user ends it. Without a setup, opens the web page and waits for one.
pub async fn run(home: &Path, options: Options) -> Result<End> {
    let server = Server::open(home).await?;
    let shared = Arc::new(Shared::new(home, options.in_background));
    let (send, mut jobs) = mpsc::channel(16);
    let commands = Commands {
        shared: shared.clone(),
        jobs: send,
    };

    if let Err(e) = serve_page(&commands).await {
        shared.print(&format!("Cannot show the web page: {e:#}"));
    }
    #[cfg(any(windows, target_os = "linux"))]
    if options.has_tray {
        crate::tray::start(commands.clone());
    }
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = shared.quit.notified() => {}
        _ = answer_callers(&server, commands.clone()) => {}
        _ = work(&commands, &mut jobs) => {}
    }
    let end = *shared.end.lock().unwrap_or_else(|e| e.into_inner());
    if end == End::Stopped {
        shared.print("Stopped.");
    }
    Ok(end)
}

async fn serve_page(commands: &Commands) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let access = Arc::new(web::Access::new(listener.local_addr()?.port()));
    let _ = commands.shared.page.set(access.clone());
    tokio::spawn(web::serve(listener, access, commands.clone()));
    Ok(())
}

async fn answer_callers(server: &Server, commands: Commands) {
    loop {
        match server.next().await {
            Ok(caller) => _ = tokio::spawn(answer(caller, commands.clone())),
            Err(_) => sleep(Duration::from_secs(1)).await,
        }
    }
}

async fn answer(mut caller: Caller, commands: Commands) {
    match caller.request().await {
        // The program ends right afterwards, so the answer goes first.
        Some(Request::Quit) => {
            let _ = caller.answer(&Answer::Done).await;
            commands.quit();
        }
        Some(request) => {
            let answer = commands.carry_out(request).await;
            let _ = caller.answer(&answer).await;
        }
        None => {}
    }
}

async fn work(commands: &Commands, jobs: &mut mpsc::Receiver<Job>) {
    let shared = &commands.shared;
    let mut announced = None;
    loop {
        let config = Config::load(&shared.home);
        let needs_setup = !Config::exists(&shared.home);
        {
            let mut status = shared.status();
            status.needs_setup = needs_setup;
            status.folder = config.map(|c| c.folder).unwrap_or_default();
        }
        let folder = shared.status().folder.clone();
        let is_new = announced.as_ref() != Some(&folder);
        announced = Some(folder.clone());

        let to_store = if needs_setup {
            if is_new {
                shared.print("Not set up yet. Opening the web page for that. `s3-sealed-sync open` opens it again.");
                commands.open_page();
            }
            let error = "it is not set up yet. Do that on the web page (`s3-sealed-sync open`)";
            wait(jobs, error).await
        } else {
            if is_new && !folder.as_os_str().is_empty() {
                shared.print(&format!("Keeping {} in sync.", folder.display()));
                if shared.is_paused() {
                    shared.print("Paused.");
                }
            }
            match tokio::task::block_in_place(|| setup::open(&shared.home)) {
                Ok(mut syncer) => {
                    syncer.set_stop(shared.stop.clone());
                    keep_in_sync(shared, jobs, &syncer).await
                }
                Err(e) => {
                    let error = format!("{e:#}");
                    shared.set_error(Some(error.clone()));
                    wait(jobs, &error).await
                }
            }
        };
        // The sync has ended here, so its files can be replaced.
        if let Some((prepared, reply)) = to_store {
            let result = tokio::task::block_in_place(|| prepared.store(&shared.home));
            let answer = match result {
                Ok(_) => {
                    shared.forget();
                    announced = None;
                    Answer::Done
                }
                Err(e) => Answer::Error(format!("{e:#}")),
            };
            let _ = reply.send(answer);
        }
    }
}

type ToStore = Option<(Box<Prepared>, Reply)>;

/// Waits a moment before the next try. Only a new setup can be used now.
async fn wait(jobs: &mut mpsc::Receiver<Job>, error: &str) -> ToStore {
    tokio::select! {
        _ = sleep(REOPEN) => None,
        Some(job) = jobs.recv() => match job {
            Job::Store(prepared, reply) => Some((prepared, reply)),
            Job::Ask(_, reply) => {
                let _ = reply.send(Answer::Error(error.to_owned()));
                None
            }
        },
    }
}

/// Syncs whenever something changes. Returns when the folder has disappeared, or with a
/// new setup.
async fn keep_in_sync(shared: &Shared, jobs: &mut mpsc::Receiver<Job>, syncer: &Syncer) -> ToStore {
    let times = Times::current();
    let changes = Arc::new(Changes::default());
    let root = syncer.folder().full("");
    let watcher = tokio::task::block_in_place(|| watch(root, changes.clone()));
    let rescan = match &watcher {
        Ok(_) => times.rescan,
        Err(e) => {
            shared.print(&format!(
                "Cannot watch the folder ({e:#}). Looking for changes every minute instead."
            ));
            times.poll
        }
    };
    let mut failures = 0;
    let mut poll_at = Instant::now();
    let mut rescan_at = Instant::now();

    while syncer.folder().is_present() {
        let due = [changes.due(&times), Some(poll_at), Some(rescan_at)];
        let due = due.into_iter().flatten().min().unwrap_or(poll_at);
        let is_paused = shared.is_paused();
        let result = tokio::select! {
            // In this order, so that a job is never kept waiting by the next sync.
            biased;
            Some(job) = jobs.recv() => {
                let (request, reply) = match job {
                    Job::Ask(request, reply) => (request, reply),
                    Job::Store(prepared, reply) => return Some((prepared, reply)),
                };
                // The user asked for this, so also while paused.
                shared.stop.store(false, Ordering::SeqCst);
                shared.status().is_syncing = true;
                let answer = syncer.handle(*request).await;
                shared.status().is_syncing = false;
                let result = match &answer {
                    Answer::Synced(report) | Answer::Restored { report, .. } => {
                        Some(Ok(report.clone()))
                    }
                    _ => None,
                };
                let _ = reply.send(answer);
                result
            }
            _ = shared.pause_changed.notified() => {
                poll_at = Instant::now();
                if shared.rescan.swap(false, Ordering::SeqCst) {
                    rescan_at = poll_at;
                }
                None
            }
            _ = sleep_until(due), if !is_paused => {
                // In this order, so that a pause at any moment is noticed.
                shared.stop.store(false, Ordering::SeqCst);
                if shared.is_paused() {
                    continue;
                }
                let now = Instant::now();
                let is_local = rescan_at <= now || changes.due(&times).is_some_and(|d| d <= now);
                let is_due = match is_local || failures > 0 {
                    true => Ok(true),
                    false => syncer.is_due().await,
                };
                match is_due {
                    Ok(false) => {
                        poll_at = Instant::now() + times.poll;
                        None
                    }
                    Ok(true) => {
                        shared.status().is_syncing = true;
                        changes.start_sync(&times);
                        let busy = || changes.busy(&times);
                        let result = syncer.sync_with(Mode {
                            quick: true,
                            busy: Some(&busy),
                            confirmed: false,
                        });
                        let result = result.await;
                        shared.status().is_syncing = false;
                        rescan_at = Instant::now() + rescan;
                        Some(result)
                    }
                    Err(e) => Some(Err(e)),
                }
            }
            // Only to calculate again when the next sync is due.
            _ = changes.noticed.notified() => None,
        };
        let Some(result) = result else {
            continue;
        };
        let is_failure = match result {
            Ok(report) => {
                shared.set_error(None);
                let conflicts = syncer.conflict_copies().unwrap_or_default();
                shared.note(&report, conflicts);
                !report.failed.is_empty()
            }
            // Reported when it is opened again.
            Err(_) if !syncer.folder().is_present() => return None,
            Err(e) => {
                shared.set_error(Some(format!("{e:#}")));
                true
            }
        };
        failures = if is_failure { failures + 1 } else { 0 };
        let wait = times.poll * 2u32.pow((failures.max(1) - 1).min(10));
        poll_at = Instant::now() + wait.min(LONGEST_RETRY);
        if is_failure {
            // Without a change there is no point in trying earlier.
            rescan_at = rescan_at.max(poll_at);
        }
    }
    None
}

impl Syncer {
    /// Does what a command asks for, in the running program or without it.
    pub async fn handle(&self, request: Request) -> Answer {
        let result = match request {
            Request::Sync { confirm } => self.sync(confirm).await.map(Answer::Synced),
            Request::Trash => self.trash().await.map(Answer::Trash),
            Request::Restore { paths } => self.restore_and_sync(&paths).await,
            // Only `run` can do the others.
            _ => Ok(Answer::Error("it is not running".into())),
        };
        result.unwrap_or_else(|e| Answer::Error(format!("{e:#}")))
    }

    async fn restore_and_sync(&self, paths: &[String]) -> Result<Answer> {
        let (paths, failed) = self.restore(paths).await?;
        let mut report = match paths.is_empty() {
            true => Report::default(),
            false => self.sync(false).await?,
        };
        report.failed.extend(failed);
        Ok(Answer::Restored { paths, report })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::tests::TestFolder;

    #[tokio::test]
    async fn only_one_runs_at_a_time() {
        let test = TestFolder::new();
        let (first, second) = tokio::join!(only_one(&test.0), only_one(&test.0));
        assert!(first.is_ok() != second.is_ok());
        drop((first, second));
        assert!(only_one(&test.0).await.unwrap().is_some());
    }
}
