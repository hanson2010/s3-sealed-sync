//! The data stored in a file's entry object.

use serde::{Deserialize, Serialize};

use crate::crypto::{ContentsId, Keys};
use crate::engine::names;
use crate::engine::rules::{Hash, Remote};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    #[serde(with = "hex_bytes")]
    pub hash: Hash,
    pub size: u64,
    /// Milliseconds since 1970, by the clock of the device that wrote the entry.
    pub modified: i64,
    /// The device that wrote the entry.
    pub device: String,
    /// Absent for empty folders, and in deletion records that can no longer be restored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contents: Option<Contents>,
    /// Present in deletion records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<Deleted>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Contents(#[serde(with = "hex_bytes")] pub [u8; 16]);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deleted {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<String>,
}

impl Entry {
    pub fn seal(&self, keys: &Keys) -> crate::crypto::Result<Vec<u8>> {
        let json = serde_json::to_vec(self).expect("an entry is plain data");
        keys.seal_record(&keys.entry_name(&self.path), &json)
    }

    /// None if the object is damaged or written by a newer version of the program.
    pub fn open(keys: &Keys, object_name: &str, object: &[u8]) -> Option<Self> {
        let json = keys.open_record(object_name, object).ok()?;
        let entry: Self = serde_json::from_slice(&json).ok()?;
        let valid =
            entry.deleted.is_some() || entry.contents.is_some() != names::is_folder(&entry.path);
        (valid && keys.entry_name(&entry.path) == object_name).then_some(entry)
    }

    pub fn contents_id(&self) -> Option<ContentsId> {
        self.contents.map(|c| ContentsId(c.0))
    }

    pub fn to_remote(&self, etag: &str) -> Remote {
        match (&self.deleted, self.contents_id()) {
            (Some(deleted), contents) => Remote::Deleted {
                etag: etag.to_owned(),
                hash: self.hash,
                contents,
                moved_to: deleted.moved_to.clone(),
            },
            (None, contents) => Remote::File {
                etag: etag.to_owned(),
                hash: self.hash,
                contents,
            },
        }
    }
}

/// Stores bytes as a hexadecimal string.
pub mod hex_bytes {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&crate::crypto::hex(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>, const N: usize>(
        d: D,
    ) -> Result<[u8; N], D::Error> {
        let text = String::deserialize(d)?;
        let digits: Option<Vec<u8>> = text
            .chars()
            .map(|c| c.to_digit(16).map(|n| n as u8))
            .collect();
        let digits = digits.filter(|d| d.len() == 2 * N);
        let digits = digits.ok_or_else(|| D::Error::custom("invalid hexadecimal text"))?;
        Ok(std::array::from_fn(|i| {
            digits[2 * i] << 4 | digits[2 * i + 1]
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> Entry {
        Entry {
            path: "docs/a.txt".into(),
            hash: [0xab; 32],
            size: 5,
            modified: -1,
            device: "laptop".into(),
            contents: Some(Contents([0x1f; 16])),
            deleted: None,
        }
    }

    #[test]
    fn entries_come_back() {
        let keys = Keys::generate().unwrap();
        let mut record = entry();
        record.contents = None;
        record.deleted = Some(Deleted {
            moved_to: Some("b".into()),
        });
        let mut folder = entry();
        folder.path = "docs/empty/".into();
        folder.contents = None;
        for entry in [entry(), record, folder] {
            let name = keys.entry_name(&entry.path);
            let object = entry.seal(&keys).unwrap();
            assert_eq!(Entry::open(&keys, &name, &object), Some(entry));
        }
    }

    #[test]
    fn invalid_entries_are_refused() {
        let keys = Keys::generate().unwrap();
        let name = keys.entry_name("docs/a.txt");
        let open = |json: &str| {
            let object = keys.seal_record(&name, json.as_bytes()).unwrap();
            Entry::open(&keys, &name, &object)
        };
        let good = serde_json::to_string(&entry()).unwrap();
        assert!(open(&good).is_some());
        assert!(open(&good.replace("docs/a.txt", "docs/b.txt")).is_none());
        assert!(open(&good.replace("1f", "1g")).is_none());
        assert!(open(&good.replace("1f1f", "1f")).is_none());
        assert!(open("not an entry").is_none());

        let mut empty = entry();
        empty.contents = None;
        assert!(open(&serde_json::to_string(&empty).unwrap()).is_none());
    }
}
