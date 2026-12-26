//! Decides which stored contents can be removed from the bucket.
//!
//! Devices agree through marks, small objects in the bucket named after the contents:
//!
//! 1. Contents that no entry or deletion record points to get a mark.
//! 2. Marked contents are never pointed to by another entry again. A device that writes an
//!    entry pointing to contents already in the bucket, or to contents it uploaded more
//!    than [`Periods::keep_new`] / 2 ago (it may have slept), checks afterwards, in this order,
//!    that there is no mark and that the contents exist. Otherwise it uploads the contents
//!    again under a new ID and corrects the entry ([`is_usable`]).
//! 3. Contents are removed if, two days after the mark, still nothing points to them.
//!
//! Why this is safe: an entry written before the mark is seen by the check in step 3. An
//! entry written after it is corrected by its writer. If the writer is stopped before it
//! can check, the two days make it very unlikely that the contents are gone; the check
//! must then be made on the next start.

use std::collections::{HashMap, HashSet};

use crate::crypto::ContentsId;

#[cfg(test)]
mod tests;

/// Seconds since 1970, by the storage server's clock only.
pub type Time = u64;

const HOUR: Time = 3600;
const DAY: Time = 24 * HOUR;

#[derive(Clone, Copy, Debug)]
pub struct Periods {
    /// How long deleted files can be restored.
    pub keep_deleted: Time,
    /// Newer contents may belong to an upload whose entry is not written yet.
    pub keep_new: Time,
    /// Time between the mark and the removal.
    pub keep_marked: Time,
}

pub const PERIODS: Periods = Periods {
    keep_deleted: 30 * DAY,
    keep_new: DAY,
    keep_marked: 2 * DAY,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    File(ContentsId),
    /// A deletion record, with its contents while they can be restored.
    Deleted(Option<ContentsId>),
    /// The entry could not be read or decrypted.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub object_name: String,
    pub etag: String,
    pub modified: Time,
    pub pointer: Pointer,
}

/// Everything in the bucket, read after `started`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub started: Time,
    pub entries: Vec<Entry>,
    pub contents: HashMap<ContentsId, Time>,
    pub marks: HashMap<ContentsId, Time>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cleanup {
    /// Take the contents out of a deletion record if it still has this version.
    EndRestore { object_name: String, etag: String },
    /// Create a mark. An existing mark is left as it is.
    Mark(ContentsId),
    /// Remove the contents, then their mark.
    Remove(ContentsId),
    /// Remove a mark whose contents are already gone.
    RemoveMark(ContentsId),
}

/// The cleanup due now. Does nothing if any entry is unreadable, because it might point to
/// any contents.
pub fn cleanup(scan: &Scan, periods: &Periods) -> Vec<Cleanup> {
    let older_than = |time: Time, age: Time| time.saturating_add(age) <= scan.started;
    let mut todo = Vec::new();
    let mut used = HashSet::new();
    for entry in &scan.entries {
        match entry.pointer {
            Pointer::Unknown => return Vec::new(),
            Pointer::Deleted(None) => {}
            Pointer::File(id) => {
                used.insert(id);
            }
            Pointer::Deleted(Some(id)) => {
                used.insert(id);
                if older_than(entry.modified, periods.keep_deleted) {
                    todo.push(Cleanup::EndRestore {
                        object_name: entry.object_name.clone(),
                        etag: entry.etag.clone(),
                    });
                }
            }
        }
    }
    for (id, uploaded) in &scan.contents {
        if used.contains(id) {
            continue;
        }
        match scan.marks.get(id) {
            None if older_than(*uploaded, periods.keep_new) => todo.push(Cleanup::Mark(*id)),
            Some(marked) if older_than(*marked, periods.keep_marked) => {
                todo.push(Cleanup::Remove(*id))
            }
            _ => {}
        }
    }
    let gone = |id: &&ContentsId| !scan.contents.contains_key(id);
    todo.extend(
        scan.marks
            .keys()
            .filter(gone)
            .map(|id| Cleanup::RemoveMark(*id)),
    );
    todo
}

/// Whether an entry just written may keep pointing to contents that were already in the
/// bucket. Look for the mark first, then for the contents.
pub fn is_usable(marked: bool, contents_exist: bool) -> bool {
    !marked && contents_exist
}
