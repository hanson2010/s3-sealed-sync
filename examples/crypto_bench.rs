//! Measures encryption speed and how much encryption adds to a sync. Build with --release.

use std::hint::black_box;
use std::io;
use std::time::Instant;

use s3_sealed_sync::crypto::{ContentsId, Keys, encrypted_len};
use sha2::{Digest, Sha256};

const MB: usize = 1_000_000;
const LARGE: usize = 256 * MB;
const SMALL: usize = 4_000;
const SMALL_COUNT: usize = 10_000;
const REPEATS: usize = 7;

/// Median, fastest and slowest of several runs, in seconds. One warm-up run is not counted.
fn time(mut work: impl FnMut()) -> (f64, f64, f64) {
    work();
    let mut runs: Vec<f64> = (0..REPEATS)
        .map(|_| {
            let start = Instant::now();
            work();
            start.elapsed().as_secs_f64()
        })
        .collect();
    runs.sort_by(f64::total_cmp);
    (runs[REPEATS / 2], runs[0], runs[REPEATS - 1])
}

fn speed(what: &str, bytes: usize, (median, fast, slow): (f64, f64, f64)) -> f64 {
    let rate = |t: f64| (bytes / MB) as f64 / t;
    println!(
        "{what:<34}{:>7.0} MB/s   (runs: {:.0} to {:.0})",
        rate(median),
        rate(slow),
        rate(fast)
    );
    median
}

fn main() {
    if cfg!(debug_assertions) {
        println!("Built without --release: these numbers mean nothing.");
    }
    let keys = Keys::generate().unwrap();
    let id = ContentsId::random().unwrap();
    let data: Vec<u8> = (0..LARGE).map(|i| ((i * 31) >> 3) as u8).collect();
    let mut object = Vec::with_capacity(encrypted_len(LARGE as u64) as usize);
    keys.seal_contents(id, &mut &data[..], &mut object).unwrap();

    println!("One core, in memory, {} MB:", LARGE / MB);
    // Sync needs the hash with or without encryption, so it is the baseline.
    let hash = speed(
        "hash only (baseline)",
        LARGE,
        time(|| {
            black_box(Sha256::digest(&data));
        }),
    );
    let seal = speed(
        "encrypt and hash",
        LARGE,
        time(|| {
            black_box(keys.seal_contents(id, &mut &data[..], &mut io::sink())).unwrap();
        }),
    );
    let open = speed(
        "decrypt, verify and hash",
        LARGE,
        time(|| {
            black_box(keys.open_contents(id, &mut &object[..], &mut io::sink())).unwrap();
        }),
    );

    let small = &data[..SMALL];
    let (per_batch, ..) = time(|| {
        for i in 0..SMALL_COUNT {
            let id = ContentsId::random().unwrap();
            keys.seal_contents(id, &mut &small[..], &mut io::sink())
                .unwrap();
            let name = keys.entry_name(&format!("folder/file {i}.txt"));
            black_box(keys.seal_record(&name, &[0; 200])).unwrap();
        }
    });
    println!(
        "\n{SMALL_COUNT} files of {SMALL} bytes, with entries: {:.2} s, {:.0} µs per file",
        per_batch,
        per_batch / SMALL_COUNT as f64 * 1e6
    );

    let file = keys.seal_key_file("a passphrase").unwrap();
    let start = Instant::now();
    black_box(Keys::open_key_file(&file, "a passphrase")).unwrap();
    println!(
        "opening the key file (once per start): {:.0} ms",
        start.elapsed().as_secs_f64() * 1e3
    );

    // Worst case: encrypting and sending never overlap.
    println!("\nTime encryption adds to moving 1 GB, if nothing overlaps:");
    for (link, mbit) in [("100 Mbit/s", 100.0), ("1 Gbit/s", 1000.0)] {
        let transfer = LARGE as f64 * 8.0 / (mbit * 1e6);
        let share = |t: f64| (t - hash).max(0.0) / (transfer + hash) * 100.0;
        println!(
            "  {link:<11} upload +{:.1}%   download +{:.1}%",
            share(seal),
            share(open)
        );
    }

    println!("\nStored size added to the contents (each file also has a small entry):");
    for len in [4_000u64, 100_000, 10_000_000, 1_000_000_000] {
        let extra = encrypted_len(len) - len;
        println!(
            "  {len:>13} bytes: +{extra} bytes, {:.3}%",
            extra as f64 / len as f64 * 100.0
        );
    }
}
