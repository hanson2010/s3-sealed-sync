//! Lets other commands talk to the running background program.
//!
//! It listens on this computer only and writes its port and a random token to a file that
//! only the user can read. Both sides send one line of JSON.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use crate::config::write_private;
use crate::engine::exclusions::Exclusions;
use crate::setup::{BucketState, Setup};
use crate::sync::{Change, Item, Report};

#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    Status,
    Sync {
        confirm: bool,
    },
    Pause,
    Resume,
    Trash,
    Restore {
        paths: Vec<String>,
    },
    /// Asks for an address that opens the web page.
    Open,
    Quit,
    /// Asks for the present settings.
    Settings,
    /// Asks what else is needed for this setup.
    Inspect(Setup),
    SetUp(Setup),
    StartAtLogin(bool),
    /// Asks what is not synced on this device.
    Exclusions,
    SetExclusions(Exclusions),
    /// Has a `run` that would end with its terminal go on in the background.
    ToBackground,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Answer {
    Done,
    /// The program ends, and a new one goes on in the background.
    Moves,
    Status(Status),
    Synced(Report),
    Trash(Vec<Item>),
    Page(String),
    Settings(Settings),
    Bucket(BucketState),
    Exclusions {
        current: Exclusions,
        defaults: Exclusions,
    },
    Restored {
        paths: Vec<String>,
        report: Report,
    },
    Error(String),
}

/// The settings, without the secrets.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    pub folder: PathBuf,
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub device: String,
    pub keys_in_file: bool,
    pub starts_at_login: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Status {
    /// Nothing can be done before the setup.
    pub needs_setup: bool,
    pub folder: PathBuf,
    pub is_syncing: bool,
    pub is_paused: bool,
    /// Why nothing can be synced at the moment.
    pub error: Option<String>,
    /// When everything was last in sync, in seconds since 1970.
    pub last_sync: Option<i64>,
    /// What the last sync left out.
    pub problems: Vec<String>,
    /// What the user has to decide before anything is synced.
    pub question: Option<String>,
    /// Conflict copies in the folder.
    pub conflicts: Vec<String>,
    /// What happened last, the newest at the end.
    pub activity: VecDeque<Event>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    /// Seconds since 1970.
    pub time: i64,
    pub text: String,
    /// The files it is about, if they are known. Not always all of them.
    pub changes: Vec<(Change, String)>,
}

pub fn random_token() -> Result<String> {
    let mut token = [0; 32];
    getrandom::fill(&mut token)?;
    Ok(crate::crypto::hex(&token))
}

#[derive(Serialize, Deserialize)]
struct Address {
    port: u16,
    token: String,
}

#[derive(Serialize, Deserialize)]
struct Message<T> {
    token: String,
    request: T,
}

fn file(home: &Path) -> PathBuf {
    home.join("run.json")
}

/// The open door for other commands. Closed when dropped.
pub struct Server {
    listener: TcpListener,
    token: String,
    file: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.file);
    }
}

/// One waiting command.
pub struct Caller {
    stream: BufReader<TcpStream>,
    token: String,
}

impl Server {
    pub async fn open(home: &Path) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let token = random_token()?;
        let address = Address {
            port: listener.local_addr()?.port(),
            token: token.clone(),
        };
        let file = file(home);
        write_private(&file, &serde_json::to_vec(&address)?)?;
        Ok(Self {
            listener,
            token,
            file,
        })
    }

    pub async fn next(&self) -> Result<Caller> {
        let (stream, _) = self.listener.accept().await?;
        Ok(Caller {
            stream: BufReader::new(stream),
            token: self.token.clone(),
        })
    }
}

impl Caller {
    /// None if the caller is not one of this program's commands.
    pub async fn request(&mut self) -> Option<Request> {
        let mut line = String::new();
        let mut limited = (&mut self.stream).take(1024 * 1024);
        let read = timeout(Duration::from_secs(5), limited.read_line(&mut line));
        read.await.ok()?.ok()?;
        let message: Message<Request> = serde_json::from_str(&line).ok()?;
        // Takes equally long wherever the first difference is.
        let differences = message
            .token
            .bytes()
            .zip(self.token.bytes())
            .fold(0, |sum, (a, b)| sum | (a ^ b));
        let is_equal = message.token.len() == self.token.len() && differences == 0;
        is_equal.then_some(message.request)
    }

    pub async fn answer(mut self, answer: &Answer) -> Result<()> {
        let mut line = serde_json::to_vec(answer)?;
        line.push(b'\n');
        self.stream.write_all(&line).await?;
        Ok(self.stream.shutdown().await?)
    }
}

/// Asks the running program. None if it is not running.
pub async fn ask(home: &Path, request: Request) -> Result<Option<Answer>> {
    let Ok(address) = fs::read(file(home)) else {
        return Ok(None);
    };
    let Ok(address) = serde_json::from_slice::<Address>(&address) else {
        return Ok(None);
    };
    // The file may be left from a program that was stopped.
    let connect = TcpStream::connect(("127.0.0.1", address.port));
    let Ok(Ok(stream)) = timeout(Duration::from_secs(5), connect).await else {
        return Ok(None);
    };
    let mut stream = BufReader::new(stream);
    let mut line = serde_json::to_vec(&Message {
        token: address.token,
        request,
    })?;
    line.push(b'\n');
    if stream.write_all(&line).await.is_err() {
        return Ok(None);
    }
    let mut answer = String::new();
    // A sync may take hours, so there is no time limit.
    match stream.read_line(&mut answer).await {
        // Another program uses the port now, or `run` has just ended.
        Ok(0) | Err(_) => Ok(None),
        Ok(_) => serde_json::from_str(&answer)
            .map(Some)
            .context("the running program gave an answer this version does not understand"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::tests::TestFolder;

    #[tokio::test]
    async fn only_callers_with_the_token_are_answered() {
        let test = TestFolder::new();
        let home = &test.0;
        assert!(ask(home, Request::Status).await.unwrap().is_none());

        let server = Server::open(home).await.unwrap();
        let serve = async {
            for _ in 0..2 {
                let mut caller = server.next().await.unwrap();
                if let Some(Request::Restore { paths }) = caller.request().await {
                    caller.answer(&Answer::Error(paths.concat())).await.unwrap();
                }
            }
        };
        let request = || Request::Restore {
            paths: vec!["a\nb".into(), "ü".into()],
        };
        let call = async {
            let answer = ask(home, request()).await.unwrap();
            assert!(matches!(answer, Some(Answer::Error(e)) if e == "a\nbü"));

            let mut address: Address =
                serde_json::from_slice(&fs::read(file(home)).unwrap()).unwrap();
            address.token.replace_range(..1, "x");
            fs::write(file(home), serde_json::to_vec(&address).unwrap()).unwrap();
            assert!(ask(home, request()).await.unwrap().is_none());
        };
        tokio::join!(serve, call);
        drop(server);
        assert!(!file(home).exists());
    }
}
