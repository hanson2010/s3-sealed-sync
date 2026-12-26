//! Everything stored in the bucket is encrypted or named here.
//!
//! Formats (all integers big-endian):
//! - key file: magic, Argon2id memory KiB / passes / lanes (u32 each), salt (16),
//!   then the encrypted master key and tag. The bytes before it are authenticated.
//! - record (entries, marker): magic, salt (32), then encrypted `length (u32) | data |
//!   zero padding` and tag. Padding to a multiple of 256 hides the length of the name.
//! - contents: magic, salt (32), then 64 KiB chunks, each followed by its tag.
//!
//! Each object is encrypted with its own key, derived from a random salt and the
//! object's name, so an object moved to another name does not decrypt. Chunk nonces hold
//! the chunk number and an end mark, so chunks cannot be cut off, reordered or added.

use std::fmt;
use std::io::{self, Read, Write};

use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use argon2::{Algorithm, Argon2, Params, Version};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

const KEY_FILE_MAGIC: &[u8; 8] = b"S3SSKEY1";
const RECORD_MAGIC: &[u8; 8] = b"S3SSREC1";
const CONTENTS_MAGIC: &[u8; 8] = b"S3SSCON1";

const MAGIC: usize = 8;
const SALT: usize = 32;
const TAG: usize = 16;
const CHUNK: usize = 64 * 1024;
const RECORD_BLOCK: usize = 256;

const KDF_SALT: usize = 16;
const KEY_FILE_HEADER: usize = MAGIC + 12 + KDF_SALT;
const KEY_FILE_LEN: usize = KEY_FILE_HEADER + 32 + TAG;

/// Largest key file costs accepted, so a forged file cannot exhaust memory.
const MAX_COST: KdfCost = KdfCost {
    memory_kib: 1024 * 1024,
    passes: 16,
    lanes: 16,
};

type Key = Zeroizing<[u8; 32]>;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The object was altered, cut short, or stored under another name, or belongs to a
    /// different master key.
    Damaged,
    /// The passphrase is wrong, or the key file was altered. The two look the same.
    WrongPassphrase,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => e.fmt(f),
            Error::Damaged => f.write_str("the encrypted data is damaged or was altered"),
            Error::WrongPassphrase => {
                f.write_str("the passphrase is wrong, or the key file is damaged")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(io::Error::from)?;
    Ok(bytes)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Name of a contents object. Random, so it says nothing about the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContentsId(pub [u8; 16]);

impl ContentsId {
    pub fn random() -> Result<Self> {
        random().map(Self)
    }

    pub fn object_name(&self) -> String {
        format!("c/{}", hex(&self.0))
    }

    /// Name of the mark that these contents are due for removal.
    pub fn mark_name(&self) -> String {
        format!("x/{}", hex(&self.0))
    }

    pub fn from_mark_name(name: &str) -> Option<Self> {
        Self::from_name(name, "x/")
    }

    pub fn from_object_name(name: &str) -> Option<Self> {
        Self::from_name(name, "c/")
    }

    fn from_name(name: &str, start: &str) -> Option<Self> {
        let digits = name.strip_prefix(start).filter(|d| d.len() == 32)?;
        let number = u128::from_str_radix(digits, 16).ok()?;
        Some(Self(number.to_be_bytes()))
    }
}

/// Length and SHA-256 of a file's unencrypted contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plain {
    pub len: u64,
    pub sha256: [u8; 32],
}

/// Size of the contents object for a file of `len` bytes.
pub fn encrypted_len(len: u64) -> u64 {
    let chunks = len.div_ceil(CHUNK as u64).max(1);
    (MAGIC + SALT) as u64 + len + chunks * TAG as u64
}

#[derive(Clone, Copy)]
struct KdfCost {
    memory_kib: u32,
    passes: u32,
    lanes: u32,
}

impl KdfCost {
    /// RFC 9106, second recommended option.
    const DEFAULT: Self = Self {
        memory_kib: 64 * 1024,
        passes: 3,
        lanes: 4,
    };

    fn passphrase_cipher(self, passphrase: &str, salt: &[u8]) -> Option<Aes256Gcm> {
        let params = Params::new(self.memory_kib, self.passes, self.lanes, Some(32)).ok()?;
        let mut key = Key::default();
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(passphrase.as_bytes(), salt, &mut *key)
            .ok()?;
        Some(cipher(&key))
    }
}

fn cipher(key: &Key) -> Aes256Gcm {
    Aes256Gcm::new(&(**key).into())
}

fn encrypt(cipher: &Aes256Gcm, nonce: [u8; 12], aad: &[u8], buf: &mut [u8]) -> Tag {
    cipher
        .encrypt_inout_detached(&Nonce::from(nonce), aad, buf.into())
        .expect("buffers are far below the AES-GCM size limit")
}

/// Decrypts `sealed` (ciphertext then tag) in place and returns the plaintext part.
fn decrypt<'a>(
    cipher: &Aes256Gcm,
    nonce: [u8; 12],
    aad: &[u8],
    sealed: &'a mut [u8],
) -> Result<&'a mut [u8]> {
    let at = sealed.len().checked_sub(TAG).ok_or(Error::Damaged)?;
    let (buf, tag) = sealed.split_at_mut(at);
    let tag: [u8; TAG] = (&*tag).try_into().expect("split at the tag length");
    cipher
        .decrypt_inout_detached(&Nonce::from(nonce), aad, (&mut *buf).into(), &tag.into())
        .map_err(|_| Error::Damaged)?;
    Ok(buf)
}

fn chunk_nonce(number: u64, last: bool) -> [u8; 12] {
    let mut nonce = [0; 12];
    nonce[3..11].copy_from_slice(&number.to_be_bytes());
    nonce[11] = last.into();
    nonce
}

/// Reads until `buf` is full or the input ends.
fn read_full(input: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Calls `each(chunk, number, last)` for every chunk of `input`, at least once.
fn for_each_chunk(
    input: &mut impl Read,
    size: usize,
    mut each: impl FnMut(&mut [u8], u64, bool) -> Result<()>,
) -> Result<()> {
    let mut current = vec![0; size];
    let mut next = vec![0; size];
    let mut len = read_full(input, &mut current)?;
    for number in 0.. {
        let next_len = read_full(input, &mut next)?;
        each(&mut current[..len], number, next_len == 0)?;
        if next_len == 0 {
            break;
        }
        std::mem::swap(&mut current, &mut next);
        len = next_len;
    }
    Ok(())
}

/// The keys of one bucket.
pub struct Keys {
    master: Key,
    names: Key,
    records: Key,
    contents: Key,
}

impl Keys {
    pub fn generate() -> Result<Self> {
        Ok(Self::from_master(Zeroizing::new(random()?)))
    }

    /// Restores keys from [`Keys::to_bytes`].
    pub fn from_bytes(master: [u8; 32]) -> Self {
        Self::from_master(Zeroizing::new(master))
    }

    /// The master key, for the system's password store only.
    pub fn to_bytes(&self) -> [u8; 32] {
        *self.master
    }

    fn from_master(master: Key) -> Self {
        let hk = Hkdf::<Sha256>::new(None, &*master);
        let derive = |purpose: &str| {
            let mut key = Key::default();
            hk.expand(purpose.as_bytes(), &mut *key)
                .expect("32 bytes is a valid HKDF length");
            key
        };
        Self {
            names: derive("s3-sealed-sync names"),
            records: derive("s3-sealed-sync records"),
            contents: derive("s3-sealed-sync contents"),
            master,
        }
    }

    /// Encrypts the master key with the passphrase. Slow on purpose.
    pub fn seal_key_file(&self, passphrase: &str) -> Result<Vec<u8>> {
        self.key_file(passphrase, KdfCost::DEFAULT, random()?)
    }

    fn key_file(&self, passphrase: &str, cost: KdfCost, salt: [u8; KDF_SALT]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(KEY_FILE_LEN);
        out.extend_from_slice(KEY_FILE_MAGIC);
        for n in [cost.memory_kib, cost.passes, cost.lanes] {
            out.extend_from_slice(&n.to_be_bytes());
        }
        out.extend_from_slice(&salt);
        let cipher = cost
            .passphrase_cipher(passphrase, &salt)
            .ok_or(Error::WrongPassphrase)?;
        let mut master = self.master.clone();
        let tag = encrypt(&cipher, [0; 12], &out, &mut *master);
        out.extend_from_slice(&*master);
        out.extend_from_slice(&tag);
        Ok(out)
    }

    /// Opens a key file. Slow on purpose.
    pub fn open_key_file(file: &[u8], passphrase: &str) -> Result<Self> {
        if file.len() != KEY_FILE_LEN || !file.starts_with(KEY_FILE_MAGIC) {
            return Err(Error::Damaged);
        }
        let (header, sealed) = file.split_at(KEY_FILE_HEADER);
        let number = |i: usize| {
            let at = MAGIC + 4 * i;
            u32::from_be_bytes(header[at..at + 4].try_into().expect("four bytes"))
        };
        let cost = KdfCost {
            memory_kib: number(0),
            passes: number(1),
            lanes: number(2),
        };
        if cost.memory_kib > MAX_COST.memory_kib
            || cost.passes > MAX_COST.passes
            || cost.lanes > MAX_COST.lanes
        {
            return Err(Error::Damaged);
        }
        let cipher = cost
            .passphrase_cipher(passphrase, &header[MAGIC + 12..])
            .ok_or(Error::Damaged)?;
        let mut sealed = Zeroizing::new(sealed.to_vec());
        let master =
            decrypt(&cipher, [0; 12], header, &mut sealed).map_err(|_| Error::WrongPassphrase)?;
        let mut key = Key::default();
        key.copy_from_slice(master);
        Ok(Self::from_master(key))
    }

    /// Name of the entry object for a file. The same path always gives the same name.
    pub fn entry_name(&self, path: &str) -> String {
        let mut mac =
            <Hmac<Sha256> as KeyInit>::new_from_slice(&*self.names).expect("any key length works");
        mac.update(path.as_bytes());
        format!("f/{}", hex(&mac.finalize().into_bytes()))
    }

    fn object_cipher(key: &Key, salt: &[u8], object_name: &str) -> Aes256Gcm {
        let mut object_key = Key::default();
        Hkdf::<Sha256>::new(Some(salt), &**key)
            .expand(object_name.as_bytes(), &mut *object_key)
            .expect("32 bytes is a valid HKDF length");
        cipher(&object_key)
    }

    /// Encrypts a small object, such as a file's entry, for storing as `object_name`.
    pub fn seal_record(&self, object_name: &str, data: &[u8]) -> Result<Vec<u8>> {
        Ok(self.record(object_name, data, random()?))
    }

    fn record(&self, object_name: &str, data: &[u8], salt: [u8; SALT]) -> Vec<u8> {
        let len = u32::try_from(data.len()).expect("records are small");
        let body = (4 + data.len()).next_multiple_of(RECORD_BLOCK);
        let mut out = Vec::with_capacity(MAGIC + SALT + body + TAG);
        out.extend_from_slice(RECORD_MAGIC);
        out.extend_from_slice(&salt);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(data);
        out.resize(MAGIC + SALT + body, 0);
        let cipher = Self::object_cipher(&self.records, &salt, object_name);
        let tag = encrypt(&cipher, [0; 12], b"", &mut out[MAGIC + SALT..]);
        out.extend_from_slice(&tag);
        out
    }

    /// Decrypts an object made by [`Keys::seal_record`] and read from `object_name`.
    pub fn open_record(&self, object_name: &str, object: &[u8]) -> Result<Vec<u8>> {
        let rest = object.strip_prefix(RECORD_MAGIC).ok_or(Error::Damaged)?;
        let (salt, sealed) = rest.split_at_checked(SALT).ok_or(Error::Damaged)?;
        let mut sealed = sealed.to_vec();
        let cipher = Self::object_cipher(&self.records, salt, object_name);
        let body = decrypt(&cipher, [0; 12], b"", &mut sealed)?;
        let (len, body) = body.split_first_chunk::<4>().ok_or(Error::Damaged)?;
        body.get(..u32::from_be_bytes(*len) as usize)
            .map(<[u8]>::to_vec)
            .ok_or(Error::Damaged)
    }

    /// Encrypts a file's contents for storing as `id`.
    pub fn seal_contents(
        &self,
        id: ContentsId,
        input: &mut impl Read,
        output: &mut impl Write,
    ) -> Result<Plain> {
        self.contents(id, input, output, random()?)
    }

    fn contents(
        &self,
        id: ContentsId,
        input: &mut impl Read,
        output: &mut impl Write,
        salt: [u8; SALT],
    ) -> Result<Plain> {
        let cipher = Self::object_cipher(&self.contents, &salt, &id.object_name());
        output.write_all(CONTENTS_MAGIC)?;
        output.write_all(&salt)?;
        let mut hash = Sha256::new();
        let mut len = 0;
        for_each_chunk(input, CHUNK, |chunk, number, last| {
            hash.update(&*chunk);
            len += chunk.len() as u64;
            let tag = encrypt(&cipher, chunk_nonce(number, last), b"", chunk);
            output.write_all(chunk)?;
            output.write_all(&tag)?;
            Ok(())
        })?;
        Ok(Plain {
            len,
            sha256: hash.finalize().into(),
        })
    }

    /// Decrypts contents read from `id`. Every chunk written to `output` is genuine, but
    /// the file is complete only if this returns `Ok`.
    pub fn open_contents(
        &self,
        id: ContentsId,
        input: &mut impl Read,
        output: &mut impl Write,
    ) -> Result<Plain> {
        let mut header = [0; MAGIC + SALT];
        if read_full(input, &mut header)? != header.len() || !header.starts_with(CONTENTS_MAGIC) {
            return Err(Error::Damaged);
        }
        let cipher = Self::object_cipher(&self.contents, &header[MAGIC..], &id.object_name());
        let mut hash = Sha256::new();
        let mut len = 0;
        for_each_chunk(input, CHUNK + TAG, |sealed, number, last| {
            let chunk = decrypt(&cipher, chunk_nonce(number, last), b"", sealed)?;
            hash.update(&*chunk);
            len += chunk.len() as u64;
            output.write_all(chunk)?;
            Ok(())
        })?;
        Ok(Plain {
            len,
            sha256: hash.finalize().into(),
        })
    }
}
