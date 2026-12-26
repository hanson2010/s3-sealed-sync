use super::*;

const CHEAP: KdfCost = KdfCost {
    memory_kib: 32,
    passes: 1,
    lanes: 1,
};
const ID: ContentsId = ContentsId([9; 16]);
const SIZES: [usize; 8] = [
    0,
    1,
    5,
    CHUNK - 1,
    CHUNK,
    CHUNK + 1,
    3 * CHUNK,
    3 * CHUNK + 7,
];

fn keys() -> Keys {
    Keys::from_master(Zeroizing::new(std::array::from_fn(|i| i as u8)))
}

fn sample(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn sha(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn seal(id: ContentsId, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let plain = keys().seal_contents(id, &mut &data[..], &mut out).unwrap();
    assert_eq!(plain.len, data.len() as u64);
    assert_eq!(hex(&plain.sha256), sha(data));
    out
}

fn open(id: ContentsId, object: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let plain = keys().open_contents(id, &mut &object[..], &mut out)?;
    assert_eq!(plain.len, out.len() as u64);
    assert_eq!(hex(&plain.sha256), sha(&out));
    Ok(out)
}

fn assert_damaged<T>(result: Result<T>, what: impl fmt::Display) {
    assert!(matches!(result, Err(Error::Damaged)), "accepted: {what}");
}

/// Hands out a few bytes at a time, as a network connection may.
struct Dribble<'a>(&'a [u8]);

impl Read for Dribble<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(1009);
        self.0.read(&mut buf[..n])
    }
}

/// The expected values come from a separate implementation in Python. If this fails, the
/// format changed and existing buckets can no longer be read.
#[test]
fn format_is_unchanged() {
    let keys = keys();
    let salt = [7; SALT];

    let name = keys.entry_name("docs/résumé.txt");
    assert_eq!(
        name,
        "f/9c3c612360df836702304f133dc7e652416ec2d4e891f97367bd21eb4bf81658"
    );
    assert_eq!(
        sha(&keys.record(&name, b"hello", salt)),
        "5045ac91054c76ea559d6edae9f1eeedc6a4de49a1a9b789ebabdb2c2795bce0"
    );
    for (len, expected) in [
        (
            0,
            "3cf97d187288ab7108205b24f9530221234e4f76bd1ab8976c4cbc017977d4f9",
        ),
        (
            5,
            "3ee76928b4f4ea405d2bddda5100c9f727296a1324cd8ae528c85d975f6d5fdd",
        ),
        (
            65536,
            "46aaf8a859113ffb762d11594ceb36583cc4d6a1481a74af0e5ef43aed35a1e5",
        ),
        (
            150_000,
            "5e8e61133c81a0ddc9f05a77d4c5d3b3f15c12e6f111480fa14b91a66142752e",
        ),
    ] {
        let mut out = Vec::new();
        keys.contents(ID, &mut &sample(len)[..], &mut out, salt)
            .unwrap();
        assert_eq!(sha(&out), expected, "contents of {len} bytes");
    }

    let cost = KdfCost {
        memory_kib: 1024,
        passes: 2,
        lanes: 4,
    };
    assert_eq!(
        sha(&keys.key_file("pässphrase", cost, [3; 16]).unwrap()),
        "499a6bab933c0888b26676495718aaa540fb65eec53e2dbc1ede827159912b36"
    );
}

#[test]
fn contents_come_back() {
    for len in SIZES {
        let data = sample(len);
        let object = seal(ID, &data);
        assert_eq!(object.len() as u64, encrypted_len(len as u64));
        assert_eq!(open(ID, &object).unwrap(), data);

        let mut slow = Vec::new();
        keys()
            .open_contents(ID, &mut Dribble(&object), &mut slow)
            .unwrap();
        assert_eq!(slow, data);
    }
}

#[test]
fn changed_contents_are_rejected() {
    let object = seal(ID, b"some file contents");
    for i in 0..object.len() {
        for bit in 0..8 {
            let mut bad = object.clone();
            bad[i] ^= 1 << bit;
            assert_damaged(open(ID, &bad), format!("byte {i}, bit {bit}"));
        }
    }

    let object = seal(ID, &sample(3 * CHUNK + 7));
    for i in (0..object.len()).step_by(20_011) {
        let mut bad = object.clone();
        bad[i] ^= 1;
        assert_damaged(open(ID, &bad), format!("byte {i} of a large object"));
    }
}

#[test]
fn shortened_or_extended_contents_are_rejected() {
    let object = seal(ID, b"some file contents");
    for len in 0..object.len() {
        assert_damaged(open(ID, &object[..len]), format!("cut to {len}"));
    }

    let object = seal(ID, &sample(3 * CHUNK));
    for chunks in 0..3 {
        let end = MAGIC + SALT + chunks * (CHUNK + TAG);
        assert_damaged(open(ID, &object[..end]), format!("only {chunks} chunks"));
    }

    let mut long = object.clone();
    long.push(0);
    assert_damaged(open(ID, &long), "one extra byte");
    long.truncate(object.len());
    long.extend_from_slice(&object[object.len() - CHUNK - TAG..]);
    assert_damaged(open(ID, &long), "last chunk repeated");
}

#[test]
fn reordered_chunks_are_rejected() {
    let mut object = seal(ID, &sample(3 * CHUNK));
    let (first, rest) = object[MAGIC + SALT..].split_at_mut(CHUNK + TAG);
    first.swap_with_slice(&mut rest[..CHUNK + TAG]);
    assert_damaged(open(ID, &object), "first two chunks swapped");
}

#[test]
fn swapped_objects_are_rejected() {
    let object = seal(ID, b"contents");
    assert_damaged(open(ContentsId([8; 16]), &object), "another contents ID");

    let keys = keys();
    let (a, b) = (keys.entry_name("a.txt"), keys.entry_name("b.txt"));
    let record = keys.seal_record(&a, b"entry").unwrap();
    assert_eq!(keys.open_record(&a, &record).unwrap(), b"entry");
    assert_damaged(keys.open_record(&b, &record), "another entry's name");
}

#[test]
fn another_bucket_key_is_rejected() {
    let other = Keys::generate().unwrap();
    let object = seal(ID, b"contents");
    assert_damaged(
        other.open_contents(ID, &mut &object[..], &mut Vec::new()),
        "contents",
    );
    let record = keys().seal_record("f/x", b"entry").unwrap();
    assert_damaged(other.open_record("f/x", &record), "record");
    assert_ne!(other.entry_name("a.txt"), keys().entry_name("a.txt"));
}

#[test]
fn records_come_back_and_changes_are_rejected() {
    let keys = keys();
    for len in [0, 1, 251, 252, 253, 5000] {
        let data = sample(len);
        let record = keys.seal_record("marker", &data).unwrap();
        assert_eq!((record.len() - MAGIC - SALT - TAG) % RECORD_BLOCK, 0);
        assert_eq!(keys.open_record("marker", &record).unwrap(), data);
    }

    let record = keys.seal_record("marker", b"data").unwrap();
    for i in 0..record.len() {
        let mut bad = record.clone();
        bad[i] ^= 1;
        assert_damaged(keys.open_record("marker", &bad), format!("byte {i}"));
        assert_damaged(
            keys.open_record("marker", &record[..i]),
            format!("cut to {i}"),
        );
    }
}

#[test]
fn nothing_readable_is_stored() {
    let secret = b"a very recognisable secret";
    let found = |object: &[u8]| object.windows(8).any(|w| secret.windows(8).any(|s| s == w));
    let keys = keys();
    assert!(!found(&seal(ID, secret)));
    assert!(!found(&keys.seal_record("marker", secret).unwrap()));
    let name = keys.entry_name("a very recognisable secret");
    assert!(!found(name.as_bytes()));
}

#[test]
fn equal_data_never_looks_equal() {
    assert_ne!(seal(ID, b"same"), seal(ID, b"same"));
    let keys = keys();
    assert_ne!(
        keys.seal_record("marker", b"same").unwrap(),
        keys.seal_record("marker", b"same").unwrap()
    );
    assert_ne!(ContentsId::random().unwrap(), ContentsId::random().unwrap());
}

#[test]
fn key_file_needs_the_right_passphrase() {
    let keys = Keys::generate().unwrap();
    let file = keys.key_file("correct", CHEAP, [1; 16]).unwrap();
    let opened = Keys::open_key_file(&file, "correct").unwrap();
    assert_eq!(opened.entry_name("a"), keys.entry_name("a"));
    for wrong in ["", "Correct", "correct "] {
        assert!(matches!(
            Keys::open_key_file(&file, wrong),
            Err(Error::WrongPassphrase)
        ));
    }
}

#[test]
fn changed_key_file_is_rejected() {
    let file = keys().key_file("correct", CHEAP, [1; 16]).unwrap();
    for i in 0..file.len() {
        // Only the lowest bit, so changed costs stay small enough to try.
        let mut bad = file.clone();
        bad[i] ^= 1;
        assert!(Keys::open_key_file(&bad, "correct").is_err(), "byte {i}");
        assert!(
            Keys::open_key_file(&file[..i], "correct").is_err(),
            "cut to {i}"
        );
    }
    let mut greedy = file.clone();
    greedy[MAGIC..MAGIC + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_damaged(Keys::open_key_file(&greedy, "correct"), "4 TiB of memory");
}

/// Uses the real cost, so it is the slowest test here.
#[test]
fn default_key_file_opens() {
    let keys = Keys::generate().unwrap();
    let file = keys.seal_key_file("correct horse").unwrap();
    let opened = Keys::open_key_file(&file, "correct horse").unwrap();
    assert_eq!(opened.entry_name("a"), keys.entry_name("a"));
}

#[test]
fn read_errors_are_passed_on() {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("disk failed"))
        }
    }
    assert!(matches!(
        keys().seal_contents(ID, &mut Broken, &mut Vec::new()),
        Err(Error::Io(_))
    ));
}

#[test]
fn object_names_come_back() {
    assert_eq!(ContentsId::from_object_name(&ID.object_name()), Some(ID));
    assert_eq!(ContentsId::from_mark_name(&ID.mark_name()), Some(ID));
    for bad in ["x/", "x/12", &ID.object_name()] {
        assert_eq!(ContentsId::from_mark_name(bad), None);
    }
}
