//! Checks that a bucket enforces the conditional writes the sync design relies on.
//!
//! Writes only under its own random prefix and removes those objects at the end.
//! Settings come from SEALED_SYNC_TEST_ENDPOINT, _BUCKET, _ACCESS_KEY_ID and
//! _SECRET_ACCESS_KEY.

use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::primitives::ByteStream;
use tokio::task::JoinSet;

/// Rounds and writers per round for the simultaneous-write checks.
const ROUNDS: usize = 20;
const WRITERS: usize = 8;
/// R2 limits how often one key may be written, so writes to the same key are spaced out.
const SAME_KEY_PAUSE: Duration = Duration::from_millis(1500);

type Res<T> = Result<T, String>;

#[derive(Clone)]
enum Cond {
    Absent,
    Match(String),
}

struct Put {
    status: u16,
    etag: Option<String>,
}

#[derive(Clone)]
struct Bucket {
    client: Client,
    name: String,
    prefix: String,
}

fn status_of<E: std::fmt::Debug>(e: &SdkError<E>) -> Res<u16> {
    e.raw_response()
        .map(|r| r.status().as_u16())
        .ok_or_else(|| format!("no response from the server: {e:?}"))
}

impl Bucket {
    fn key(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    async fn put(&self, name: &str, body: &str, cond: Cond) -> Res<Put> {
        let req = self
            .client
            .put_object()
            .bucket(&self.name)
            .key(self.key(name))
            .body(ByteStream::from(body.as_bytes().to_vec()));
        let req = match cond {
            Cond::Absent => req.if_none_match("*"),
            Cond::Match(etag) => req.if_match(etag),
        };
        match req.send().await {
            Ok(out) => Ok(Put {
                status: 200,
                etag: out.e_tag().map(str::to_owned),
            }),
            Err(e) => Ok(Put {
                status: status_of(&e)?,
                etag: None,
            }),
        }
    }

    async fn create(&self, name: &str, body: &str) -> Res<String> {
        let put = self.put(name, body, Cond::Absent).await?;
        put.etag
            .ok_or_else(|| format!("could not create {name}: HTTP {}", put.status))
    }

    /// Body, or None if the object does not exist.
    async fn get(&self, name: &str) -> Res<Option<String>> {
        match self
            .client
            .get_object()
            .bucket(&self.name)
            .key(self.key(name))
            .send()
            .await
        {
            Ok(out) => {
                let bytes = out
                    .body
                    .collect()
                    .await
                    .map_err(|e| e.to_string())?
                    .into_bytes();
                Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
            }
            Err(e) if status_of(&e)? == 404 => Ok(None),
            Err(e) => Err(format!("could not read {name}: HTTP {}", status_of(&e)?)),
        }
    }

    /// Keys and ETags under the test prefix.
    async fn list(&self) -> Res<Vec<(String, Option<String>)>> {
        let mut found = Vec::new();
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.name)
            .prefix(&self.prefix)
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|e| format!("could not list: {e:?}"))?;
            for o in page.contents() {
                if let Some(k) = o.key() {
                    found.push((k.to_owned(), o.e_tag().map(str::to_owned)));
                }
            }
        }
        Ok(found)
    }

    async fn clean_up(&self) -> Res<()> {
        let mut jobs = JoinSet::new();
        for (key, _) in self.list().await? {
            let b = self.clone();
            jobs.spawn(async move {
                b.client
                    .delete_object()
                    .bucket(&b.name)
                    .key(key)
                    .send()
                    .await
                    .map(|_| ())
            });
        }
        while let Some(done) = jobs.join_next().await {
            done.map_err(|e| e.to_string())?
                .map_err(|e| format!("could not delete: {e:?}"))?;
        }
        match self.list().await?.len() {
            0 => Ok(()),
            n => Err(format!("{n} test objects are left under {}", self.prefix)),
        }
    }
}

#[derive(Default)]
struct Report {
    failed: usize,
}

impl Report {
    fn check(&mut self, ok: bool, what: &str, detail: String) {
        println!("{}  {what} ({detail})", if ok { "PASS" } else { "FAIL" });
        self.failed += usize::from(!ok);
    }
}

/// One round: every writer sends the same condition at once. Returns the statuses and
/// whether exactly one write won and is the one stored.
async fn race(b: Bucket, name: String, replace: bool) -> Res<(Vec<u16>, bool)> {
    let cond = if replace {
        let etag = b.create(&name, "start").await?;
        tokio::time::sleep(SAME_KEY_PAUSE).await;
        Cond::Match(etag)
    } else {
        Cond::Absent
    };
    let mut writers = JoinSet::new();
    for i in 0..WRITERS {
        let (b, name, cond) = (b.clone(), name.clone(), cond.clone());
        writers.spawn(async move {
            let body = format!("writer {i}");
            b.put(&name, &body, cond).await.map(|p| (p.status, body))
        });
    }
    let mut statuses = Vec::new();
    let mut winners = Vec::new();
    while let Some(done) = writers.join_next().await {
        let (status, body) = done.map_err(|e| e.to_string())??;
        if status == 200 {
            winners.push(body);
        }
        statuses.push(status);
    }
    let stored = b.get(&name).await?;
    let ok = winners.len() == 1 && stored.as_ref() == winners.first();
    Ok((statuses, ok))
}

async fn races(b: &Bucket, report: &mut Report, replace: bool) -> Res<()> {
    let mut rounds = JoinSet::new();
    for r in 0..ROUNDS {
        rounds.spawn(race(b.clone(), format!("race-{replace}-{r}"), replace));
    }
    let mut good = 0;
    let mut counts = std::collections::BTreeMap::new();
    while let Some(done) = rounds.join_next().await {
        let (statuses, ok) = done.map_err(|e| e.to_string())??;
        good += usize::from(ok);
        for s in statuses {
            *counts.entry(s).or_insert(0) += 1;
        }
    }
    let what = if replace {
        "simultaneous replacements: exactly one wins"
    } else {
        "simultaneous creations: exactly one wins"
    };
    report.check(
        good == ROUNDS,
        what,
        format!("{good}/{ROUNDS} rounds, HTTP counts {counts:?}"),
    );
    Ok(())
}

async fn checks(b: &Bucket, report: &mut Report) -> Res<()> {
    let first = b.create("entry", "one").await?;
    report.check(true, "create when absent is accepted", "HTTP 200".into());

    tokio::time::sleep(SAME_KEY_PAUSE).await;
    let p = b.put("entry", "bad", Cond::Absent).await?;
    report.check(
        p.status == 412,
        "create when present is refused",
        format!("HTTP {}", p.status),
    );

    tokio::time::sleep(SAME_KEY_PAUSE).await;
    let p = b.put("entry", "two", Cond::Match(first.clone())).await?;
    report.check(
        p.status == 200,
        "replace with the current ETag is accepted",
        format!("HTTP {}", p.status),
    );
    let second = p.etag;

    tokio::time::sleep(SAME_KEY_PAUSE).await;
    let p = b.put("entry", "bad", Cond::Match(first)).await?;
    report.check(
        p.status == 412,
        "replace with an old ETag is refused",
        format!("HTTP {}", p.status),
    );

    let stored = b.get("entry").await?;
    report.check(
        stored.as_deref() == Some("two"),
        "refused writes changed nothing",
        format!("{stored:?}"),
    );

    let listed = b.list().await?;
    let etag = listed
        .iter()
        .find(|(k, _)| *k == b.key("entry"))
        .and_then(|(_, e)| e.clone());
    report.check(
        etag.is_some() && etag == second,
        "listing shows the ETag the write returned",
        format!("listed {etag:?}, returned {second:?}"),
    );

    let p = b
        .put(
            "missing",
            "bad",
            Cond::Match("\"00000000000000000000000000000000\"".into()),
        )
        .await?;
    let stored = b.get("missing").await?;
    report.check(
        matches!(p.status, 404 | 412) && stored.is_none(),
        "replace of a missing object is refused",
        format!("HTTP {}", p.status),
    );

    races(b, report, false).await?;
    races(b, report, true).await
}

fn setting(name: &str) -> Res<String> {
    let name = format!("SEALED_SYNC_TEST_{name}");
    std::env::var(&name).map_err(|_| format!("{name} is not set"))
}

async fn run() -> Res<usize> {
    let config = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("auto"))
        .endpoint_url(setting("ENDPOINT")?)
        .credentials_provider(Credentials::new(
            setting("ACCESS_KEY_ID")?,
            setting("SECRET_ACCESS_KEY")?,
            None,
            None,
            "environment",
        ))
        .force_path_style(true)
        // A hidden retry could turn a successful write into a refusal and spoil the counts.
        .retry_config(RetryConfig::disabled())
        .timeout_config(
            TimeoutConfig::builder()
                .operation_timeout(Duration::from_secs(30))
                .build(),
        )
        .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
        .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
        .build();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let b = Bucket {
        client: Client::from_conf(config),
        name: setting("BUCKET")?,
        prefix: format!("s3-sealed-sync-check-{nanos}-{}/", std::process::id()),
    };

    let mut report = Report::default();
    let outcome = checks(&b, &mut report).await;
    let cleaned = b.clean_up().await;
    outcome?;
    cleaned?;
    println!("Test objects removed.");
    Ok(report.failed)
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(0) => {
            println!("All checks passed.");
            ExitCode::SUCCESS
        }
        Ok(n) => {
            println!("{n} checks failed.");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("Stopped: {e}");
            ExitCode::from(2)
        }
    }
}
