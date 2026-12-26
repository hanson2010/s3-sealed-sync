//! Tries syncing with three simulated devices on a real bucket, then measures the first
//! sync of many tiny files, with 32 and 128 at the same time. Build with --release.
//!
//!     sync_check [number of tiny files]
//!
//! Uses only temporary folders and its own random prefix, and removes both at the end.
//! Settings come from the same variables as for `r2_check`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use futures_util::stream::{self, StreamExt};
use s3_sealed_sync::crypto::ContentsId;
use s3_sealed_sync::engine::names::OWN_FOLDER;
use s3_sealed_sync::entry::Entry;
use s3_sealed_sync::files::Folder;
use s3_sealed_sync::remote::{Access, Body, Remote};
use s3_sealed_sync::setup::{self, Bucket};
use s3_sealed_sync::state::Database;
use s3_sealed_sync::sync::{Mode, Report, Syncer};

const PASSPHRASE: &str = "a test passphrase";
const TINY: usize = 2_000;

struct Device {
    folder: PathBuf,
    syncer: Syncer,
}

impl Device {
    async fn new(remote: &Remote, base: &Path, name: &str) -> Result<Self> {
        let folder = base.join(name);
        fs::create_dir(&folder)?;
        let bucket = setup::inspect(remote).await?;
        let keys = setup::keys(remote, bucket, PASSPHRASE).await?;
        let files = Folder::new(folder.clone());
        files.create_own()?;
        Database::create(&files.database())?;
        let syncer = Syncer::open(files, remote.clone(), keys, name.into())?;
        Ok(Self { folder, syncer })
    }

    async fn sync(&self) -> Result<Report> {
        let report = self.syncer.sync(false).await?;
        ensure!(report.failed.is_empty(), "failed: {:?}", report.failed);
        ensure!(report.pause.is_none(), "paused: {:?}", report.pause);
        Ok(report)
    }

    fn write(&self, path: &str, data: impl AsRef<[u8]>) -> Result<()> {
        let full = self.folder.join(path);
        fs::create_dir_all(full.parent().context("no parent")?)?;
        Ok(fs::write(full, data)?)
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        Ok(fs::rename(self.folder.join(from), self.folder.join(to))?)
    }

    fn files(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut files = BTreeMap::new();
        let mut folders = vec![self.folder.clone()];
        while let Some(folder) = folders.pop() {
            for item in fs::read_dir(folder)? {
                let path = item?.path();
                let name = path.strip_prefix(&self.folder)?.to_string_lossy();
                let name = name.replace('\\', "/");
                if name == OWN_FOLDER {
                    continue;
                }
                match path.is_dir() {
                    true if fs::read_dir(&path)?.next().is_none() => {
                        files.insert(name + "/", vec![]);
                    }
                    true => folders.push(path),
                    false => _ = files.insert(name, fs::read(path)?),
                }
            }
        }
        Ok(files)
    }
}

async fn settle(devices: &[&Device]) -> Result<BTreeMap<String, Vec<u8>>> {
    for _ in 0..3 {
        for device in devices {
            device.sync().await?;
        }
    }
    let files = devices[0].files()?;
    for device in devices {
        ensure!(device.files()? == files, "the devices differ");
    }
    Ok(files)
}

fn values(files: &BTreeMap<String, Vec<u8>>) -> Vec<&str> {
    let mut values: Vec<&str> = files
        .values()
        .map(|v| std::str::from_utf8(v).unwrap_or("binary"))
        .collect();
    values.sort();
    values
}

async fn setup_needs_the_passphrase(remote: &Remote, _: &[Device; 3]) -> Result<()> {
    let bucket = setup::inspect(remote).await?;
    ensure!(matches!(bucket, Bucket::InUse(_)), "no key file found");
    ensure!(
        setup::keys(remote, bucket, "wrong").await.is_err(),
        "a wrong passphrase was accepted"
    );
    Ok(())
}

async fn files_arrive(_: &Remote, [a, b, c]: &[Device; 3]) -> Result<()> {
    a.write("docs/plan.txt", "plan")?;
    a.write("docs/深い/résumé.txt", "text")?;
    a.write("empty", "")?;
    let large: Vec<u8> = (0..12_000_000u32)
        .map(|i| (i.wrapping_mul(i) >> 7) as u8)
        .collect();
    a.write("large.bin", &large)?;
    ensure!(a.sync().await?.uploaded == 4);
    ensure!(b.sync().await?.downloaded == 4);
    ensure!(b.files()? == a.files()?, "the devices differ");
    let report = b.sync().await?;
    ensure!(report.uploaded + report.downloaded == 0, "synced again");
    settle(&[a, b, c]).await?;
    Ok(())
}

async fn renames_move_no_contents(_: &Remote, [a, b, c]: &[Device; 3]) -> Result<()> {
    a.rename("docs", "papers")?;
    a.rename("large.bin", "papers/large.bin")?;
    for (device, name) in [(a, "sender"), (b, "receiver")] {
        let r = device.sync().await?;
        ensure!(
            (r.uploaded, r.downloaded, r.reused) == (0, 0, 3),
            "{name}: {r:?}"
        );
    }
    let files = settle(&[a, b, c]).await?;
    ensure!(files.len() == 4 && files.contains_key("papers/large.bin"));
    Ok(())
}

async fn edits_on_two_devices_are_both_kept(_: &Remote, [a, b, c]: &[Device; 3]) -> Result<()> {
    a.write("note.txt", "first")?;
    settle(&[a, b, c]).await?;
    a.write("note.txt", "edited on a")?;
    b.write("note.txt", "edited on b")?;
    let files = settle(&[a, b, c]).await?;
    let values = values(&files);
    ensure!(values.contains(&"edited on a") && values.contains(&"edited on b"));
    Ok(())
}

async fn an_edit_beats_a_delete(_: &Remote, [a, b, c]: &[Device; 3]) -> Result<()> {
    a.write("both.txt", "first")?;
    a.write("gone.txt", "first")?;
    settle(&[a, b, c]).await?;
    fs::remove_file(a.folder.join("both.txt"))?;
    fs::remove_file(a.folder.join("gone.txt"))?;
    b.write("both.txt", "edited")?;
    let files = settle(&[a, b, c]).await?;
    ensure!(files.get("both.txt").is_some_and(|v| v == b"edited"));
    ensure!(!files.contains_key("gone.txt"), "a delete was undone");
    Ok(())
}

async fn empty_folders_come_and_go(_: &Remote, [a, b, c]: &[Device; 3]) -> Result<()> {
    fs::create_dir_all(a.folder.join("outer/inner"))?;
    ensure!(settle(&[a, b, c]).await?.contains_key("outer/inner/"));
    // Filled on another device, then emptied again.
    b.write("outer/inner/file", "text")?;
    ensure!(!settle(&[a, b, c]).await?.contains_key("outer/inner/"));
    fs::remove_file(c.folder.join("outer/inner/file"))?;
    ensure!(settle(&[a, b, c]).await?.contains_key("outer/inner/"));
    // A deleted folder does not come back as an empty one.
    a.write("outer/inner/file", "text")?;
    settle(&[a, b, c]).await?;
    fs::remove_dir_all(b.folder.join("outer"))?;
    settle(&[a, b, c]).await?;
    ensure!(!a.folder.join("outer").exists(), "the folder came back");
    Ok(())
}

async fn deleted_files_can_be_restored(_: &Remote, [a, b, c]: &[Device; 3]) -> Result<()> {
    a.write("trash/one", "one")?;
    a.write("trash/two", "two")?;
    settle(&[a, b, c]).await?;
    fs::remove_dir_all(a.folder.join("trash"))?;
    settle(&[a, b, c]).await?;
    let trash = b.syncer.trash().await?;
    let found = trash.iter().filter(|i| i.path.starts_with("trash/"));
    ensure!(found.count() == 2, "not in the trash");
    let (restored, failed) = b.syncer.restore(&["trash".into()]).await?;
    ensure!(restored.len() == 2 && failed.is_empty(), "{failed:?}");
    let files = settle(&[a, b, c]).await?;
    ensure!(files.get("trash/two").is_some_and(|v| v == b"two"));
    Ok(())
}

async fn the_marker_tells_about_changes(_: &Remote, [a, b, c]: &[Device; 3]) -> Result<()> {
    settle(&[a, b, c]).await?;
    ensure!(!a.syncer.is_due().await?, "due without a change");
    b.write("marker.txt", "new")?;
    b.sync().await?;
    ensure!(a.syncer.is_due().await?, "the change was not noticed");
    let quick = Mode {
        quick: true,
        ..Mode::default()
    };
    a.syncer.sync_with(quick).await?;
    ensure!(a.folder.join("marker.txt").exists(), "the file is missing");
    // Now from what it remembers.
    a.write("marker.txt", "newer")?;
    a.syncer.sync_with(quick).await?;
    ensure!(!a.syncer.is_due().await?, "due after its own change");
    let files = settle(&[a, b, c]).await?;
    ensure!(files.get("marker.txt").is_some_and(|v| v == b"newer"));
    Ok(())
}

async fn simultaneous_syncs_lose_nothing(_: &Remote, devices: &[Device; 3]) -> Result<()> {
    let [a, b, c] = devices;
    for (device, name) in devices.iter().zip(["a", "b", "c"]) {
        for i in 0..8 {
            device.write(&format!("same/{i}"), format!("{name}{i}"))?;
        }
    }
    let (x, y, z) = futures_util::join!(a.sync(), b.sync(), c.sync());
    x?;
    y?;
    z?;
    let files = settle(&[a, b, c]).await?;
    let values = values(&files);
    for name in ["a", "b", "c"] {
        for i in 0..8 {
            ensure!(values.contains(&&*format!("{name}{i}")), "lost {name}{i}");
        }
    }
    Ok(())
}

/// Finds a file's entry through the program's own database.
fn entry(device: &Device, path: &str) -> Result<(String, String, Entry)> {
    let database = Database::open(&Folder::new(device.folder.clone()).database())?;
    let known = database.entries()?;
    known
        .into_iter()
        .find(|(_, (_, entry))| entry.path == path)
        .map(|(name, (etag, entry))| (name, etag, entry))
        .context("no entry")
}

async fn marked_contents_are_not_reused(remote: &Remote, [a, b, c]: &[Device; 3]) -> Result<()> {
    a.write("marked.txt", "marked")?;
    settle(&[a, b, c]).await?;
    let old = entry(a, "marked.txt")?
        .2
        .contents_id()
        .context("no contents")?;
    remote.put(&old.mark_name(), Body::Bytes(vec![])).await?;
    a.write("copy.txt", "marked")?;
    a.sync().await?;
    let new = entry(a, "copy.txt")?.2.contents_id();
    ensure!(
        new.is_some() && new != Some(old),
        "marked contents were reused"
    );
    ensure!(settle(&[a, b, c]).await?.contains_key("copy.txt"));
    Ok(())
}

async fn a_damaged_entry_deletes_nothing(remote: &Remote, [a, b, c]: &[Device; 3]) -> Result<()> {
    let (name, ..) = entry(a, "marked.txt")?;
    let (good, _) = remote.get_bytes(&name).await?.context("no entry")?;
    let mut bad = good.clone();
    bad[100] ^= 1;
    remote.put(&name, Body::Bytes(bad)).await?;
    for device in [a, b] {
        let report = device.sync().await?;
        ensure!(report.skipped.len() == 1, "{report:?}");
        ensure!(device.folder.join("marked.txt").exists(), "file deleted");
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    remote.put(&name, Body::Bytes(good)).await?;
    settle(&[a, b, c]).await?;
    Ok(())
}

fn seconds(what: &str, files: usize, time: Duration) {
    let time = time.as_secs_f64();
    println!(
        "  {what:<44}{time:>7.1} s  {:>6.0} files/s",
        files as f64 / time
    );
}

async fn measure(remote: &Remote, base: &Path, count: usize) -> Result<()> {
    let mut send = Device::new(remote, base, "send").await?;
    let mut receive = Device::new(remote, base, "receive").await?;
    // The files from the checks are not part of the measurement.
    send.sync().await?;
    for parallel in [32, 128] {
        let data = |i: usize| {
            let mut data = format!("file {i} {parallel}\n").into_bytes();
            data.resize(TINY, b'.');
            data
        };
        for i in 0..count {
            send.write(&format!("tiny{parallel}/{}/{i}.txt", i % 50), data(i))?;
        }
        receive.sync().await?;
        send.syncer.set_parallel(parallel);
        receive.syncer.set_parallel(parallel);

        println!("\n{count} files of {TINY} bytes, {parallel} at the same time:");
        let start = Instant::now();
        let results = stream::iter(0..count)
            .map(|i| async move {
                let name = format!("plain{parallel}/{i}");
                remote.put(&name, Body::Bytes(data(i))).await
            })
            .buffer_unordered(parallel)
            .collect::<Vec<_>>();
        for result in results.await {
            result?;
        }
        seconds("plain uploads, one request each", count, start.elapsed());

        let start = Instant::now();
        let report = send.sync().await?;
        let time = start.elapsed();
        ensure!(report.uploaded == count, "{report:?}");
        seconds("first sync, encrypted", count, time);

        let start = Instant::now();
        send.sync().await?;
        seconds("next sync, nothing changed", count, start.elapsed());

        let start = Instant::now();
        let report = receive.sync().await?;
        let time = start.elapsed();
        ensure!(report.downloaded == count, "{report:?}");
        seconds("first sync of another device", count, time);
    }
    ensure!(send.files()? == receive.files()?, "the devices differ");
    Ok(())
}

async fn checks(remote: &Remote, base: &Path) -> Result<usize> {
    let devices = [
        Device::new(remote, base, "a").await?,
        Device::new(remote, base, "b").await?,
        Device::new(remote, base, "c").await?,
    ];
    let mut failed = 0;
    macro_rules! check {
        ($($name:ident)*) => {$(
            let result = $name(remote, &devices).await;
            let what = stringify!($name).replace('_', " ");
            match result {
                Ok(()) => println!("PASS  {what}"),
                Err(e) => {
                    failed += 1;
                    println!("FAIL  {what}: {e:#}");
                }
            }
        )*};
    }
    check!(
        setup_needs_the_passphrase
        files_arrive
        renames_move_no_contents
        edits_on_two_devices_are_both_kept
        an_edit_beats_a_delete
        empty_folders_come_and_go
        deleted_files_can_be_restored
        the_marker_tells_about_changes
        simultaneous_syncs_lose_nothing
        marked_contents_are_not_reused
        a_damaged_entry_deletes_nothing
    );
    Ok(failed)
}

async fn clean_up(remote: &Remote) -> Result<()> {
    let objects = remote.list("").await?;
    let results = stream::iter(&objects)
        .map(|o| remote.remove(&o.name))
        .buffer_unordered(64)
        .collect::<Vec<_>>();
    for result in results.await {
        result?;
    }
    ensure!(remote.is_empty().await?, "test objects are left");
    println!("\n{} test objects removed.", objects.len());
    Ok(())
}

fn setting(name: &str) -> Result<String> {
    let name = format!("SEALED_SYNC_TEST_{name}");
    std::env::var(&name).with_context(|| format!("{name} is not set"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let count = match std::env::args().nth(1) {
        Some(n) => n.parse().context("the number of files")?,
        None => 1000,
    };
    let id = ContentsId::random()?.object_name().replace('/', "-");
    let remote = Remote::new(&Access {
        endpoint: setting("ENDPOINT")?,
        bucket: setting("BUCKET")?,
        prefix: format!("s3-sealed-sync-check-{id}/"),
        access_key_id: setting("ACCESS_KEY_ID")?,
        secret_access_key: setting("SECRET_ACCESS_KEY")?,
    });
    let base = std::env::temp_dir().join(format!("s3-sealed-sync-check-{id}"));
    fs::create_dir(&base)?;

    let failed = checks(&remote, &base).await;
    let measured = match &failed {
        Ok(0) => measure(&remote, &base, count).await,
        _ => Ok(()),
    };
    let cleaned = clean_up(&remote).await;
    fs::remove_dir_all(&base)?;
    let failed = failed?;
    measured?;
    cleaned?;
    if failed > 0 {
        bail!("{failed} checks failed");
    }
    println!("All checks passed.");
    Ok(())
}
