use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use s3_sealed_sync::browser;
use s3_sealed_sync::config::{self, Config};
use s3_sealed_sync::control::{self, Answer, Request, Status};
use s3_sealed_sync::run::{self, End, Options};
use s3_sealed_sync::service;
use s3_sealed_sync::setup::{self, BucketState, Setup};
use s3_sealed_sync::sync::Report;

/// Keeps a folder on several devices in sync through your own bucket. File names and
/// contents are encrypted before they leave this device.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Connect a folder on this device to a bucket. `run` can also do this, on the web page
    Init(Init),
    /// Sync once
    Sync {
        /// Carry on after a pause because of many deletes or an emptied bucket
        #[arg(long)]
        confirm: bool,
    },
    /// Keep the folder in sync until stopped with Ctrl+C. Opens the web page if it is not
    /// set up yet, or is already running
    Run {
        /// Do not show the tray icon
        #[arg(long)]
        no_tray: bool,
        /// Write to run.log in the folder for settings instead of the console
        #[arg(long, hide = true)]
        background: bool,
    },
    /// End `run`
    Stop,
    /// Open the web page of `run` in the browser
    Open,
    /// Start `run` at login
    #[command(subcommand)]
    Service(Service),
    /// Show what `run` is doing
    Status,
    /// Pause `run`, also after a restart
    Pause,
    /// Continue after `pause`
    Resume,
    /// List or restore deleted files
    #[command(subcommand)]
    Trash(Trash),
}

#[derive(Clone, Copy, Subcommand)]
enum Service {
    /// Start `run` now and at every login
    Install,
    /// No longer start `run` at login. If it is running, it goes on
    Uninstall,
}

#[derive(Subcommand)]
enum Trash {
    /// List the files deleted in the last 30 days
    List {
        /// Also list the old names of renamed files
        #[arg(long)]
        all: bool,
    },
    /// Restore deleted files on all devices
    Restore {
        /// Paths as shown by `trash list`, or folders for everything deleted in them
        #[arg(required = true)]
        paths: Vec<String>,
    },
}

#[derive(Args)]
struct Init {
    /// Folder to sync. It is created if it does not exist
    folder: PathBuf,
    /// Address of the storage provider, such as https://<account id>.r2.cloudflarestorage.com
    #[arg(long)]
    endpoint: String,
    #[arg(long)]
    bucket: String,
    /// Use only this part of the bucket
    #[arg(long, default_value = "")]
    prefix: String,
    /// Name of this device in conflict copies [default: the computer's name]
    #[arg(long)]
    device: Option<String>,
    /// Store the keys in a file that only you can read, not in the system's password store
    #[arg(long)]
    keys_in_file: bool,
    /// Replace the existing setup of this device. No file is changed
    #[arg(long)]
    replace: bool,
}

/// Takes a secret from an environment variable, or asks for it without showing it.
fn secret(variable: &str, question: &str) -> Result<String> {
    if let Ok(value) = std::env::var(variable)
        && !value.is_empty()
    {
        return Ok(value);
    }
    if !std::io::stdin().is_terminal() {
        bail!("{variable} is not set, and there is no terminal to ask for it");
    }
    let value = rpassword::prompt_password(format!("{question}: "))?;
    if value.trim().is_empty() {
        bail!("nothing was entered");
    }
    Ok(value)
}

async fn init(args: Init) -> Result<()> {
    let home = config::home()?;
    if Config::exists(&home) {
        if !args.replace {
            bail!("this device is already set up. To start again, add `--replace`");
        }
        if control::ask(&home, Request::Status).await?.is_some() {
            bail!("`run` is running. End it first with `s3-sealed-sync stop`");
        }
    }
    let mut setup = Setup {
        folder: std::path::absolute(args.folder)?,
        endpoint: args.endpoint,
        bucket: args.bucket,
        prefix: args.prefix,
        device: args.device.unwrap_or_default(),
        access_key_id: secret("S3_SEALED_SYNC_ACCESS_KEY_ID", "Access key ID")?,
        secret_access_key: secret("S3_SEALED_SYNC_SECRET_ACCESS_KEY", "Secret access key")?,
        keys_in_file: args.keys_in_file,
        start_again: true,
        ..Setup::default()
    };
    let state = setup.clone().inspect(&home).await?;
    setup.expected = Some(state);

    let variable = "S3_SEALED_SYNC_PASSPHRASE";
    setup.passphrase = if state == BucketState::New {
        println!(
            "This is a new bucket. Choose a passphrase to encrypt it. Every device needs it \
             once.\nIt cannot be recovered: without it, the files in the bucket are lost."
        );
        let passphrase = secret(variable, "New passphrase")?;
        if secret(variable, "The same passphrase again")? != passphrase {
            bail!("the two passphrases are different");
        }
        passphrase
    } else {
        println!("This bucket is already in use by another device of yours.");
        secret(variable, "Its passphrase")?
    };
    let config = setup.prepare(&home).await?.store(&home)?;
    println!(
        "Ready. `s3-sealed-sync run` keeps {} in sync",
        config.folder.display()
    );
    Ok(())
}

/// Lets the running program do it, or does it here if there is none.
async fn carry_out(request: impl Fn() -> Request) -> Result<Answer> {
    let home = config::home()?;
    let answer = match control::ask(&home, request()).await? {
        Some(answer) => answer,
        None => setup::open(&home)?.handle(request()).await,
    };
    match answer {
        Answer::Error(e) => bail!(e),
        answer => Ok(answer),
    }
}

/// Unlike println, does not panic if the output is closed.
fn print(line: impl std::fmt::Display) -> Result<()> {
    Ok(writeln!(std::io::stdout().lock(), "{line}")?)
}

async fn sync(confirm: bool) -> Result<bool> {
    let answer = carry_out(|| Request::Sync { confirm }).await;
    let Answer::Synced(report) = answer.context("sync stopped")? else {
        bail!("unexpected answer");
    };
    print_report(&report)
}

/// Returns whether everything is in sync.
fn print_report(report: &Report) -> Result<bool> {
    let (news, problems) = (report.news(), report.problems());
    for line in news.iter().chain(&problems) {
        print(line)?;
    }
    if let Some(question) = report.question() {
        print(format!("Waiting for you: {question}"))?;
        print("To continue, run `s3-sealed-sync sync --confirm`.")?;
    }
    if report.interrupted {
        print("Paused before the end.")?;
    } else if !report.failed.is_empty() {
        print("Some things failed. The next sync tries them again.")?;
    } else if news.is_empty() && report.pause.is_none() {
        print("Nothing to do.")?;
    }
    Ok(report.is_success())
}

fn local_time(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0).map_or("unknown".into(), |time| {
        let time = time.with_timezone(&chrono::Local);
        time.format("%Y-%m-%d %H:%M").to_string()
    })
}

async fn status() -> Result<bool> {
    let home = config::home()?;
    let config = Config::load(&home)?;
    print(format!("Folder: {}", config.folder.display()))?;
    let Some(Answer::Status(status)) = control::ask(&home, Request::Status).await? else {
        print("Not running. `s3-sealed-sync run` starts it.")?;
        if run::is_paused(&home) {
            print("Paused. `s3-sealed-sync resume` continues.")?;
        }
        return Ok(false);
    };
    let state = match &status {
        Status {
            is_syncing: true, ..
        } => "Syncing.",
        Status {
            is_paused: true, ..
        } => "Paused. `s3-sealed-sync resume` continues.",
        Status { error: Some(_), .. } => "Cannot sync at the moment.",
        _ => "Running.",
    };
    print(state)?;
    if let Some(error) = &status.error {
        print(format!("Reason: {error}"))?;
    }
    match status.last_sync {
        Some(time) => print(format!("Last complete sync: {}", local_time(time)))?,
        None => print("No complete sync since the start.")?,
    }
    for line in &status.problems {
        print(line)?;
    }
    for path in &status.conflicts {
        print(format!("Conflict copy: {path}"))?;
    }
    if let Some(question) = &status.question {
        print(format!("Waiting for you: {question}"))?;
        print("To continue, run `s3-sealed-sync sync --confirm`.")?;
    }
    Ok(status.error.is_none() && status.problems.is_empty() && status.question.is_none())
}

async fn pause(paused: bool) -> Result<bool> {
    let home = config::home()?;
    Config::load(&home)?;
    let request = match paused {
        true => Request::Pause,
        false => Request::Resume,
    };
    let answer = control::ask(&home, request).await?;
    match &answer {
        Some(Answer::Error(e)) => bail!("{e}"),
        Some(_) => {}
        None => run::set_paused(&home, paused)?,
    }
    print(if paused { "Paused." } else { "Resumed." })?;
    if answer.is_none() {
        print("`run` is not running.")?;
    }
    Ok(true)
}

async fn trash(command: Trash) -> Result<bool> {
    match command {
        Trash::List { all } => {
            let Answer::Trash(mut items) = carry_out(|| Request::Trash).await? else {
                bail!("unexpected answer");
            };
            items.retain(|item| all || item.renamed_to.is_none());
            for item in &items {
                let what = match &item.renamed_to {
                    Some(to) => format!("renamed to {to} on"),
                    None => "deleted on".into(),
                };
                print(format!(
                    "{}  {}  ({} bytes, {what} {})",
                    local_time(item.deleted.try_into()?),
                    item.path,
                    item.size,
                    item.device
                ))?;
            }
            if items.is_empty() {
                print("The trash is empty.")?;
            }
            Ok(true)
        }
        Trash::Restore { paths } => {
            let request = || Request::Restore {
                paths: paths.clone(),
            };
            let Answer::Restored { paths, report } = carry_out(request).await? else {
                bail!("unexpected answer");
            };
            for path in &paths {
                print(format!("Restored: {path}"))?;
            }
            for line in report.problems() {
                print(line)?;
            }
            Ok(report.is_success())
        }
    }
}

async fn run(options: Options) -> Result<bool> {
    let home = config::home()?;
    let run = async {
        let Some(lock) = run::only_one(&home).await? else {
            // At login there is nobody waiting for the page.
            if options.in_background || !std::io::stdout().is_terminal() {
                return Ok(());
            }
            print("It is already running. Opening its web page.")?;
            return open_page().await.map(|_| ());
        };
        let End::Moves { with_page } = run::run(&home, options).await? else {
            return Ok(());
        };
        drop(lock);
        start_in_background(&home).await?;
        print("S3 Sealed Sync goes on in the background. You can close this window.")?;
        if with_page {
            open_page().await?;
        }
        Ok(())
    };
    let result = run.await;
    if let Err(e) = &result
        && options.in_background
    {
        run::write_log(&home, &format!("Error: {e:#}"));
    }
    result.map(|()| true)
}

/// Starts `run` in the background, and waits until it answers.
async fn start_in_background(home: &Path) -> Result<()> {
    service::start().context("could not start `run` in the background")?;
    for _ in 0..100 {
        if control::ask(home, Request::Status).await?.is_some() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("`run` did not start in the background");
}

async fn stop() -> Result<bool> {
    let answer = control::ask(&config::home()?, Request::Quit).await?;
    print(match answer {
        Some(_) => "Stopped.",
        None => "`run` is not running.",
    })?;
    Ok(true)
}

async fn open_page() -> Result<bool> {
    match control::ask(&config::home()?, Request::Open).await? {
        Some(Answer::Page(link)) => {
            // On Linux it is not known whether a browser really started.
            if browser::open(&link).is_err() || !cfg!(windows) {
                print(format!(
                    "If no browser opens, use this address. It works once, within a minute:\n{link}"
                ))?;
            }
            Ok(true)
        }
        Some(Answer::Error(e)) => bail!(e),
        Some(_) => bail!("unexpected answer"),
        None => bail!("`run` is not running. Start it with `s3-sealed-sync run`"),
    }
}

async fn service(command: Service) -> Result<bool> {
    let home = config::home()?;
    match command {
        Service::Install => {
            service::install()?;
            match control::ask(&home, Request::ToBackground).await? {
                Some(Answer::Error(e)) => bail!(e),
                // The one in a terminal starts the other one itself.
                Some(_) => {}
                None => start_in_background(&home).await?,
            }
            print("`run` runs in the background, now and after every login.")?;
        }
        Service::Uninstall => {
            service::uninstall()?;
            print("`run` no longer starts at login.")?;
            if control::ask(&home, Request::Status).await?.is_some() {
                print("It is still running. `s3-sealed-sync stop` ends it.")?;
            }
        }
    }
    Ok(true)
}

#[tokio::main]
async fn main() {
    let result = match Cli::parse().command {
        Command::Init(args) => init(args).await.map(|()| true),
        Command::Sync { confirm } => sync(confirm).await,
        Command::Run {
            no_tray,
            background,
        } => {
            let options = Options {
                in_background: background,
                has_tray: !no_tray,
            };
            run(options).await
        }
        Command::Stop => stop().await,
        Command::Open => open_page().await,
        Command::Service(command) => service(command).await,
        Command::Status => status().await,
        Command::Pause => pause(true).await,
        Command::Resume => pause(false).await,
        Command::Trash(command) => trash(command).await,
    };
    let code = match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            eprintln!("Error: {e:#}");
            1
        }
    };
    // Without waiting for a file that is still being read or written. Every sync can be
    // interrupted at any point.
    std::process::exit(code)
}
