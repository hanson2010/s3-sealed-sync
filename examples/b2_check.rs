//! Finds out what Backblaze B2 offers to keep devices from overwriting each other's
//! changes: conditional writes, or else versions that keep every simultaneous write.
//!
//! With the argument `order`, tests for about 10 minutes whether the order of versions is
//! the same for everyone and never changes afterwards. A second number shortens the test.
//!
//! Asks for the bucket and its keys, or takes them from SEALED_SYNC_B2_ENDPOINT, _BUCKET,
//! _KEY_ID and _APPLICATION_KEY. Writes only under its own random prefix, and removes all
//! versions of those objects at the end.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
    StalledStreamProtectionConfig,
};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::primitives::ByteStream;
use futures_util::StreamExt;
use sync_wrapper::SyncStream;
use tokio::task::JoinSet;

const ROUNDS: usize = 10;
const WRITERS: usize = 8;

type Res<T> = Result<T, String>;

#[derive(Clone)]
enum Cond {
    None,
    Absent,
    Match(String),
}

/// What the server answered to a write.
struct Put {
    status: u16,
    /// The server's explanation of a refusal.
    reason: String,
    etag: String,
    version: Option<String>,
}

impl Put {
    fn is_stored(&self) -> bool {
        self.status == 200
    }

    fn describe(&self) -> String {
        match self.is_stored() {
            true => "accepted".into(),
            false => format!("HTTP {} {}", self.status, self.reason),
        }
    }
}

struct Version {
    key: String,
    id: String,
    is_latest: bool,
}

#[derive(Clone)]
struct Bucket {
    client: Client,
    name: String,
    prefix: String,
}

fn refusal<E: ProvideErrorMetadata + std::fmt::Debug>(e: &SdkError<E>) -> Res<(u16, String)> {
    let Some(response) = e.raw_response() else {
        return Err(format!("no answer from the server: {e:?}"));
    };
    let code = e.code().unwrap_or_default();
    let message = e.message().unwrap_or_default();
    Ok((response.status().as_u16(), format!("{code}: {message}")))
}

fn failure<E: ProvideErrorMetadata + std::fmt::Debug>(what: &str, e: SdkError<E>) -> String {
    match refusal(&e) {
        Ok((status, reason)) => format!("could not {what}: HTTP {status} {reason}"),
        Err(e) => format!("could not {what}: {e}"),
    }
}

impl Bucket {
    fn key(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    async fn put(&self, name: &str, body: &str, cond: Cond) -> Res<Put> {
        let request = self
            .client
            .put_object()
            .bucket(&self.name)
            .key(self.key(name))
            .body(ByteStream::from(body.as_bytes().to_vec()));
        let request = match cond {
            Cond::None => request,
            Cond::Absent => request.if_none_match("*"),
            Cond::Match(etag) => request.if_match(etag),
        };
        match request.send().await {
            Ok(done) => Ok(Put {
                status: 200,
                reason: String::new(),
                etag: done.e_tag().unwrap_or_default().to_owned(),
                version: done.version_id().map(str::to_owned),
            }),
            Err(e) => {
                let (status, reason) = refusal(&e)?;
                Ok(Put {
                    status,
                    reason,
                    etag: String::new(),
                    version: None,
                })
            }
        }
    }

    /// Writes without a condition, which must work.
    async fn write(&self, name: &str, body: &str) -> Res<Put> {
        let put = self.put(name, body, Cond::None).await?;
        match put.is_stored() {
            true => Ok(put),
            false => Err(format!("could not write: {}", put.describe())),
        }
    }

    /// The contents and version of an object that must exist.
    async fn read(&self, name: &str) -> Res<(String, Option<String>)> {
        let request = self.client.get_object().bucket(&self.name);
        let found = request.key(self.key(name)).send().await;
        let found = found.map_err(|e| failure("read", e))?;
        let version = found.version_id().map(str::to_owned);
        let bytes = found.body.collect().await.map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&bytes.into_bytes()).into_owned();
        Ok((text, version))
    }

    /// All versions, and markers of deleted objects, whose name starts with `name`.
    async fn versions(&self, name: &str) -> Res<Vec<Version>> {
        let mut found = Vec::new();
        let (mut key, mut id) = (None, None);
        loop {
            let request = self.client.list_object_versions().bucket(&self.name);
            let request = request.prefix(self.key(name));
            let request = request.set_key_marker(key).set_version_id_marker(id);
            let page = request.send().await;
            let page = page.map_err(|e| failure("list versions", e))?;
            let versions = page.versions().iter();
            found.extend(versions.map(|v| Version {
                key: v.key().unwrap_or_default().to_owned(),
                id: v.version_id().unwrap_or_default().to_owned(),
                is_latest: v.is_latest().unwrap_or_default(),
            }));
            let markers = page.delete_markers().iter();
            found.extend(markers.map(|m| Version {
                key: m.key().unwrap_or_default().to_owned(),
                id: m.version_id().unwrap_or_default().to_owned(),
                is_latest: m.is_latest().unwrap_or_default(),
            }));
            if !page.is_truncated().unwrap_or_default() {
                return Ok(found);
            }
            key = page.next_key_marker().map(str::to_owned);
            id = page.next_version_id_marker().map(str::to_owned);
        }
    }

    async fn clean_up(&self) -> Res<()> {
        let versions = futures_util::stream::iter(self.versions("").await?);
        let mut deleted = versions
            .map(|version| {
                let request = self.client.delete_object().bucket(&self.name);
                request.key(version.key).version_id(version.id).send()
            })
            .buffer_unordered(16);
        while let Some(done) = deleted.next().await {
            done.map_err(|e| failure("delete", e))?;
        }
        drop(deleted);
        match self.versions("").await?.len() {
            0 => Ok(()),
            n => Err(format!("{n} test objects are left under {}", self.prefix)),
        }
    }
}

/// Whether both kinds of conditional writes are enforced, one after the other.
async fn conditions(b: &Bucket) -> Res<bool> {
    println!("\n1. Conditional writes");
    let new = b.put("new", "one", Cond::Absent).await?;
    println!("   Create if absent, and it is absent: {}", new.describe());

    let first = b.write("entry", "one").await?;
    let present = b.put("entry", "bad", Cond::Absent).await?;
    println!("   Create if absent, but it exists: {}", present.describe());
    let second = b.write("entry", "two").await?;
    let outdated = b.put("entry", "bad", Cond::Match(first.etag)).await?;
    println!("   Replace an old state: {}", outdated.describe());
    let (stored, _) = b.read("entry").await?;
    println!("   Contents afterwards: {stored:?} (\"two\" is right)");
    let current = Cond::Match(second.etag);
    let current = b.put("entry", "three", current).await?;
    println!("   Replace the current state: {}", current.describe());

    Ok(new.is_stored()
        && present.status == 412
        && outdated.status == 412
        && stored == "two"
        && current.is_stored())
}

/// Lets all writers write the same object at once.
async fn write_at_once<T: Send + 'static, F>(
    b: &Bucket,
    name: &str,
    write: impl Fn(Bucket, String, String) -> F,
) -> Res<Vec<T>>
where
    F: Future<Output = Res<T>> + Send + 'static,
{
    let mut writers = JoinSet::new();
    for i in 0..WRITERS {
        writers.spawn(write(b.clone(), name.to_owned(), format!("writer {i}")));
    }
    let mut results = Vec::new();
    while let Some(done) = writers.join_next().await {
        results.push(done.map_err(|e| e.to_string())??);
    }
    Ok(results)
}

/// Whether exactly one of several simultaneous conditional writes wins.
async fn races(b: &Bucket) -> Res<bool> {
    println!("\n2. {WRITERS} conditional writes at once, {ROUNDS} rounds of each kind");
    let mut good = 0;
    let mut answers = BTreeMap::new();
    for round in 0..ROUNDS * 2 {
        let name = format!("race-{round}");
        let cond = match round < ROUNDS {
            true => Cond::Absent,
            false => Cond::Match(b.write(&name, "start").await?.etag),
        };
        let results = write_at_once(b, &name, |b, name, body| {
            let cond = cond.clone();
            async move { Ok((b.put(&name, &body, cond).await?, body)) }
        });
        let results = results.await?;
        let (stored, _) = b.read(&name).await?;
        let mut winners = results.iter().filter(|(put, _)| put.is_stored());
        let winner = winners.next();
        good += usize::from(
            winner.is_some_and(|(_, body)| *body == stored) && winners.next().is_none(),
        );
        for (put, _) in &results {
            *answers.entry(put.status).or_insert(0) += 1;
        }
    }
    println!("   Exactly one won in {good} of {} rounds", ROUNDS * 2);
    println!("   Answers by HTTP status: {answers:?}");
    Ok(good == ROUNDS * 2)
}

/// Whether versions could replace conditional writes: every write must be kept, and of two
/// simultaneous writers at least one must see the other's version right after its own write.
async fn versions(b: &Bucket) -> Res<bool> {
    println!("\n3. {WRITERS} plain writes at once, {ROUNDS} rounds: are all versions kept?");
    let (mut kept, mut noticed, mut agreed) = (0, 0, 0);
    for round in 0..ROUNDS {
        let name = format!("versions-{round}");
        let seen = write_at_once(b, &name, |b, name, body| async move {
            let own = b.write(&name, &body).await?.version;
            let own = own.ok_or("the server returns no version of a write")?;
            let listed = b.versions(&name).await?;
            let ids: HashSet<String> = listed.into_iter().map(|v| v.id).collect();
            Ok((own, ids))
        });
        let seen = match seen.await {
            Err(e) if e.contains("returns no version") => {
                println!("   {e}");
                return Ok(false);
            }
            seen => seen?,
        };
        let listed = b.versions(&name).await?;
        let ids: HashSet<&String> = listed.iter().map(|v| &v.id).collect();
        let written: HashSet<&String> = seen.iter().map(|(own, _)| own).collect();
        kept += usize::from(written.len() == WRITERS && ids == written);

        let is_noticed = seen.iter().enumerate().all(|(i, (own, ids))| {
            let mut others = seen[..i].iter();
            ids.contains(own)
                && others.all(|(other, theirs)| ids.contains(other) || theirs.contains(own))
        });
        noticed += usize::from(is_noticed);

        let (_, read) = b.read(&name).await?;
        let mut latest = listed.iter().filter(|v| v.is_latest);
        let one = latest.next().map(|v| v.id.clone());
        agreed += usize::from(one.is_some() && one == read && latest.next().is_none());
    }
    println!("   All versions kept: {kept} of {ROUNDS} rounds");
    println!("   Every conflict seen by at least one writer: {noticed} of {ROUNDS} rounds");
    println!("   Listing and reading agree on the latest: {agreed} of {ROUNDS} rounds");
    Ok([kept, noticed, agreed] == [ROUNDS; 3])
}

async fn checks(b: &Bucket) -> Res<()> {
    b.write("access", "hello").await?;
    let (text, _) = b.read("access").await?;
    if text != "hello" {
        return Err(format!("read {text:?} instead of what was written"));
    }
    println!("Access works.");
    let has_conditions = conditions(b).await?;
    let is_safe = if has_conditions {
        races(b).await?
    } else {
        println!("\n2. Skipped: conditional writes are not enforced");
        false
    };
    let has_versions = versions(b).await?;
    let word = |yes| if yes { "YES" } else { "NO" };
    println!("\nConditional writes are safe: {}", word(is_safe));
    println!("Versions could replace them: {}", word(has_versions));
    Ok(())
}

/// One listing of an object's versions, newest first, and when it was made.
struct Look {
    start: Instant,
    end: Instant,
    ids: Vec<String>,
}

struct Written {
    start: Instant,
    end: Instant,
    id: String,
}

/// Everything seen of one object.
#[derive(Default)]
struct History {
    writes: Vec<Written>,
    looks: Vec<Look>,
}

type Histories = Arc<Mutex<BTreeMap<String, History>>>;

/// What must never happen if the versions are to replace conditional writes.
#[derive(Default)]
struct Violations {
    /// A finished write was not in a later listing.
    missing: usize,
    /// A version appeared below one that was already listed, or their order changed.
    inserted: usize,
    /// A write that began after another one had finished was listed as the older one.
    reversed: usize,
    /// How long after a listing the wrongly placed version was finished.
    latest: Duration,
}

impl History {
    fn check(&self, found: &mut Violations) {
        for look in &self.looks {
            let place: HashMap<&String, usize> = look.ids.iter().zip(0..).collect();
            let done = self.writes.iter().filter(|w| w.end < look.start);
            found.missing += done.filter(|w| !place.contains_key(&w.id)).count();
        }
        // What was listed once must stay the oldest part of every later listing.
        for earlier in &self.looks {
            for later in self.looks.iter().filter(|l| l.start > earlier.end) {
                if later.ids.ends_with(&earlier.ids) {
                    continue;
                }
                found.inserted += 1;
                let seen: HashSet<&String> = earlier.ids.iter().collect();
                let old_part = later.ids.iter().skip_while(|id| !seen.contains(id));
                for id in old_part.filter(|id| !seen.contains(id)) {
                    let write = self.writes.iter().find(|w| w.id == *id);
                    let late = write.map(|w| w.end.saturating_duration_since(earlier.end));
                    found.latest = found.latest.max(late.unwrap_or_default());
                }
            }
        }
        let Some(last) = self.looks.iter().max_by_key(|l| l.start) else {
            return;
        };
        let place: HashMap<&String, usize> = last.ids.iter().zip(0..).collect();
        for first in &self.writes {
            for second in self.writes.iter().filter(|w| w.start > first.end) {
                if let (Some(a), Some(b)) = (place.get(&first.id), place.get(&second.id)) {
                    found.reversed += usize::from(a < b);
                }
            }
        }
    }
}

/// An upload whose second half arrives late, as over a bad connection.
fn slow_body(text: &str, pause: Duration) -> ByteStream {
    let (first, second) = text.split_at(text.len() / 2);
    let parts = [
        (first.to_owned(), Duration::ZERO),
        (second.to_owned(), pause),
    ];
    let parts = futures_util::stream::iter(parts).then(|(part, pause)| async move {
        tokio::time::sleep(pause).await;
        Ok::<_, std::io::Error>(http_body::Frame::data(bytes::Bytes::from(part)))
    });
    ByteStream::from_body_1_x(http_body_util::StreamBody::new(SyncStream::new(parts)))
}

impl Bucket {
    /// Writes, and lists right afterwards as a device would.
    async fn write_and_look(
        &self,
        name: &str,
        number: usize,
        pause: Option<Duration>,
        histories: &Histories,
    ) -> Res<()> {
        let text = format!("{number:-<200}");
        let start = Instant::now();
        let request = self.client.put_object().bucket(&self.name);
        let request = request.key(self.key(name));
        let request = match pause {
            Some(pause) => request
                .body(slow_body(&text, pause))
                .content_length(text.len() as i64),
            None => request.body(ByteStream::from(text.into_bytes())),
        };
        let done = request.send().await.map_err(|e| failure("write", e))?;
        let end = Instant::now();
        let id = done.version_id().unwrap_or_default().to_owned();
        let write = Written { start, end, id };
        {
            let mut all = histories.lock().unwrap_or_else(|e| e.into_inner());
            all.entry(self.key(name)).or_default().writes.push(write);
        }
        self.look(name, histories).await
    }

    /// Lists the versions of all objects whose name starts with `name`.
    async fn look(&self, name: &str, histories: &Histories) -> Res<()> {
        let start = Instant::now();
        let listed = self.versions(name).await?;
        let end = Instant::now();
        let mut objects: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for version in listed {
            objects.entry(version.key).or_default().push(version.id);
        }
        let mut all = histories.lock().unwrap_or_else(|e| e.into_inner());
        for (key, ids) in objects {
            let look = Look { start, end, ids };
            all.entry(key).or_default().looks.push(look);
        }
        Ok(())
    }
}

/// Requests that failed for a passing reason, such as a busy server.
static FAILED: AtomicUsize = AtomicUsize::new(0);

/// Counts a failed request, and stops the test only if there are many.
fn allow(result: Res<()>) -> Res<()> {
    match result {
        Err(e) if FAILED.fetch_add(1, Ordering::SeqCst) >= 100 => Err(e),
        _ => Ok(()),
    }
}

async fn finish(mut jobs: JoinSet<Res<()>>) -> Res<()> {
    while let Some(done) = jobs.join_next().await {
        allow(done.map_err(|e| e.to_string())?)?;
    }
    Ok(())
}

/// Reports one part of the test. Returns whether the order was reliable.
fn report(what: &str, start: &str, histories: &Histories) -> bool {
    let all = histories.lock().unwrap_or_else(|e| e.into_inner());
    let mut found = Violations::default();
    let (mut writes, mut looks) = (0, 0);
    for (key, history) in all.iter() {
        if key.contains(start) {
            history.check(&mut found);
            writes += history.writes.len();
            looks += history.looks.len();
        }
    }
    let is_good = found.missing + found.inserted + found.reversed == 0 && writes > 0;
    println!("{}  {what}", if is_good { "PASS" } else { "FAIL" });
    println!("      {writes} writes, {looks} listings of an object");
    if !is_good {
        println!(
            "      finished writes missing in a later listing: {}",
            found.missing
        );
        println!(
            "      pairs of listings with a changed order: {}",
            found.inserted
        );
        println!("      later writes listed as older: {}", found.reversed);
        println!(
            "      latest wrongly placed write: {:.1?} after",
            found.latest
        );
    }
    is_good
}

/// Whether the order of versions is the same for everyone and never changes afterwards.
/// `scale` shortens the test for local trials.
async fn order(b: &Bucket, scale: f64) -> Res<()> {
    let histories = Histories::default();
    let seconds = move |s: f64| Duration::from_secs_f64(s * scale);
    println!("This takes about {:.0} minutes.", (10.0 * scale).max(1.0));

    // Several devices change the same file at the same moment.
    let mut jobs = JoinSet::new();
    for round in 0..50 {
        for writer in 0..8 {
            let (b, histories) = (b.clone(), histories.clone());
            let name = format!("burst-{round:02}");
            jobs.spawn(async move {
                tokio::time::sleep(seconds(round as f64)).await;
                b.write_and_look(&name, writer, None, &histories).await
            });
        }
    }
    finish(jobs).await?;
    println!("1 of 4 done");

    // An upload begins first and ends last, while others write the same file.
    let mut jobs = JoinSet::new();
    for round in 0..40 {
        for writer in 0..5 {
            let (b, histories) = (b.clone(), histories.clone());
            let name = format!("slow-{round:02}");
            jobs.spawn(async move {
                tokio::time::sleep(seconds(round as f64)).await;
                let pause = (writer == 0).then_some(Duration::from_secs(6));
                tokio::time::sleep(Duration::from_secs(writer as u64)).await;
                b.write_and_look(&name, writer, pause, &histories).await
            });
        }
    }
    finish(jobs).await?;
    println!("2 of 4 done");

    // Changes at random moments for a longer time. Every tenth listing covers all files.
    let mut jobs = JoinSet::new();
    for writer in 0..16 {
        let (b, histories) = (b.clone(), histories.clone());
        jobs.spawn(async move {
            let until = Instant::now() + seconds(240.0);
            let mut turn = 0;
            while Instant::now() < until {
                let mut random = [0; 2];
                getrandom::fill(&mut random).map_err(|e| e.to_string())?;
                let name = format!("mixed-{}", random[0] % 4);
                let number = writer * 1000 + turn;
                allow(b.write_and_look(&name, number, None, &histories).await)?;
                if turn % 10 == 9 {
                    allow(b.look("mixed-", &histories).await)?;
                }
                turn += 1;
                tokio::time::sleep(seconds(random[1] as f64 / 32.0)).await;
            }
            Ok(())
        });
    }
    finish(jobs).await?;
    println!("3 of 4 done. Waiting, to see whether the order still changes");

    for turn in 0..3 {
        if turn > 0 {
            tokio::time::sleep(seconds(120.0)).await;
        }
        for start in ["burst-", "slow-", "mixed-"] {
            // Without the last listing there is no result.
            let mut result = b.look(start, &histories).await;
            for _ in 0..5 {
                if result.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                result = b.look(start, &histories).await;
            }
            result?;
        }
    }

    println!();
    let good = [
        report("Simultaneous writes", "burst-", &histories),
        report("Slow uploads that end late", "slow-", &histories),
        report("Many writes over a longer time", "mixed-", &histories),
    ];
    let failed = FAILED.load(Ordering::SeqCst);
    println!("\nRequests that failed and were left out: {failed}");
    let is_reliable = good.iter().all(|good| *good);
    let word = if is_reliable { "YES" } else { "NO" };
    println!("The order of versions is reliable: {word}");
    Ok(())
}

fn setting(name: &str, question: &str, is_secret: bool) -> Res<String> {
    let text = match std::env::var(format!("SEALED_SYNC_B2_{name}")) {
        Ok(text) => text,
        Err(_) if is_secret => rpassword::prompt_password(format!("{question} (hidden): "))
            .map_err(|e| e.to_string())?,
        Err(_) => {
            print!("{question}: ");
            std::io::stdout().flush().map_err(|e| e.to_string())?;
            let mut line = String::new();
            let read = std::io::stdin().read_line(&mut line);
            read.map_err(|e| e.to_string())?;
            line
        }
    };
    match text.trim() {
        "" => Err(format!("{question}: nothing was entered")),
        text => Ok(text.to_owned()),
    }
}

async fn run() -> Res<()> {
    let endpoint = setting("ENDPOINT", "Endpoint, as shown for the bucket", false)?;
    let endpoint = match endpoint.contains("://") {
        true => endpoint,
        false => format!("https://{endpoint}"),
    };
    // B2 expects the region that is part of the endpoint: s3.<region>.backblazeb2.com
    let host = endpoint.split("://").nth(1).unwrap_or_default();
    let is_b2 = host.trim_end_matches('/').ends_with(".backblazeb2.com");
    if !is_b2 && !endpoint.starts_with("http://127.0.0.1:") {
        return Err("the endpoint must look like s3.us-west-004.backblazeb2.com".into());
    }
    let region = match is_b2 {
        true => host.split('.').nth(1).unwrap_or_default().to_owned(),
        false => "us-east-1".into(),
    };
    let name = setting("BUCKET", "Bucket name", false)?;
    let credentials = Credentials::new(
        setting("KEY_ID", "keyID", true)?,
        setting("APPLICATION_KEY", "applicationKey", true)?,
        None,
        None,
        "b2_check",
    );
    let config = aws_sdk_s3::Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new(region.clone()))
        .endpoint_url(endpoint)
        .credentials_provider(credentials)
        .force_path_style(true)
        // Some uploads are slow on purpose.
        .stalled_stream_protection(StalledStreamProtectionConfig::disabled())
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
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH);
    let nanos = nanos.map_err(|e| e.to_string())?.as_nanos();
    let b = Bucket {
        client: Client::from_conf(config),
        name,
        prefix: format!("s3-sealed-sync-check-{nanos}-{}/", std::process::id()),
    };
    println!("Region: {region}");
    let mut arguments = std::env::args().skip(1);
    let outcome = match arguments.next().as_deref() {
        Some("order") => {
            let scale = arguments.next().and_then(|a| a.parse().ok());
            order(&b, scale.unwrap_or(1.0)).await
        }
        _ => checks(&b).await,
    };
    let mut cleaned = b.clean_up().await;
    for _ in 0..5 {
        if cleaned.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        cleaned = b.clean_up().await;
    }
    outcome?;
    cleaned?;
    println!("Test objects removed.");
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Stopped: {e}");
            ExitCode::FAILURE
        }
    }
}
