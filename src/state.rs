//! What this device remembers between syncs, in a SQLite database.
//!
//! Losing the last changes in a crash is harmless: the next sync finds out again.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::crypto::ContentsId;
use crate::engine::names;
use crate::engine::rules::{ETag, Hash, Synced};
use crate::entry::Entry;

const VERSION: i64 = 1;

pub struct Database {
    connection: Mutex<Connection>,
}

/// Size and modification time (nanoseconds since 1970). While they stay the same, a file is
/// taken to be unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    pub modified: i64,
}

impl Database {
    /// Creates an empty database, replacing an existing one.
    pub fn create(path: &Path) -> Result<()> {
        for end in ["", "-wal", "-shm"] {
            let mut file = path.as_os_str().to_owned();
            file.push(end);
            match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).context("could not replace the local database");
                }
                _ => {}
            }
        }
        let connection = Connection::open(path)?;
        connection.execute_batch(&format!(
            "BEGIN;
             -- Entries in the bucket, decrypted.
             CREATE TABLE entries(name TEXT PRIMARY KEY, etag TEXT NOT NULL, entry TEXT NOT NULL)
                 WITHOUT ROWID;
             -- The last state that was equal here and in the bucket. No hash: deleted.
             CREATE TABLE synced(path TEXT PRIMARY KEY, etag TEXT NOT NULL, hash BLOB)
                 WITHOUT ROWID;
             -- Hashes of local files.
             CREATE TABLE hashes(path TEXT PRIMARY KEY, size INTEGER NOT NULL,
                 modified INTEGER NOT NULL, hash BLOB NOT NULL) WITHOUT ROWID;
             -- Entries that point to contents from another entry and are not yet checked.
             CREATE TABLE unchecked(path TEXT PRIMARY KEY, contents BLOB NOT NULL)
                 WITHOUT ROWID;
             PRAGMA user_version = {VERSION};
             COMMIT;"
        ))?;
        Ok(())
    }

    pub fn open(path: &Path) -> Result<Self> {
        // Opening a missing file would create an empty database.
        if !path.is_file() {
            bail!("the local database is missing");
        }
        let connection = Connection::open(path)?;
        connection.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        // Things to remember that are not about a file.
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS notes(name TEXT PRIMARY KEY, value TEXT NOT NULL)
                 WITHOUT ROWID;",
        )?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version != VERSION {
            bail!("the local database belongs to another version of this program");
        }
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs one statement that changes data. Statements are kept prepared.
    fn change(&self, sql: &str, values: impl rusqlite::Params) -> Result<()> {
        self.connection().prepare_cached(sql)?.execute(values)?;
        Ok(())
    }

    /// Known entries by object name, with their ETags.
    pub fn entries(&self) -> Result<HashMap<String, (ETag, Entry)>> {
        let connection = self.connection();
        let mut query = connection.prepare("SELECT name, etag, entry FROM entries")?;
        let rows = query.query_map([], |r| {
            Ok((r.get(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        rows.map(|row| {
            let (name, etag, entry) = row?;
            Ok((name, (etag, serde_json::from_str(&entry)?)))
        })
        .collect()
    }

    pub fn set_entry(&self, name: &str, etag: &str, entry: &Entry) -> Result<()> {
        self.change(
            "INSERT OR REPLACE INTO entries VALUES (?, ?, ?)",
            params![name, etag, serde_json::to_string(entry)?],
        )
    }

    pub fn forget_entry(&self, name: &str) -> Result<()> {
        self.change("DELETE FROM entries WHERE name = ?", [name])
    }

    pub fn synced(&self) -> Result<HashMap<String, Synced>> {
        let connection = self.connection();
        let mut query = connection.prepare("SELECT path, etag, hash FROM synced")?;
        let rows = query.query_map([], |r| {
            let etag = r.get(1)?;
            let synced = match r.get::<_, Option<Hash>>(2)? {
                Some(hash) => Synced::File { hash, etag },
                None => Synced::Deleted { etag },
            };
            Ok((r.get(0)?, synced))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Synced files that are conflict copies.
    pub fn conflict_copies(&self) -> Result<Vec<String>> {
        let connection = self.connection();
        let mut query = connection.prepare_cached(
            "SELECT path FROM synced WHERE hash IS NOT NULL AND path LIKE '% (conflict, %'
             ORDER BY path",
        )?;
        let paths = query.query_map([], |r| r.get(0))?;
        let mut paths: Vec<String> = paths.collect::<rusqlite::Result<_>>()?;
        paths.retain(|path| names::is_conflict_copy(path));
        Ok(paths)
    }

    pub fn set_synced(&self, path: &str, synced: &Synced) -> Result<()> {
        let (etag, hash) = match synced {
            Synced::Never => return self.change("DELETE FROM synced WHERE path = ?", [path]),
            Synced::File { hash, etag } => (etag, Some(hash)),
            Synced::Deleted { etag } => (etag, None),
        };
        self.change(
            "INSERT OR REPLACE INTO synced VALUES (?, ?, ?)",
            params![path, etag, hash],
        )
    }

    /// Notes that an entry was rewritten without a change to the file. Does nothing if this
    /// device was not up to date with the old entry.
    pub fn follow_entry(&self, path: &str, old: &str, new: &str) -> Result<()> {
        self.change(
            "UPDATE synced SET etag = ?3 WHERE path = ?1 AND etag = ?2",
            [path, old, new],
        )
    }

    pub fn note(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .connection()
            .prepare_cached("SELECT value FROM notes WHERE name = ?")?
            .query_row([name], |r| r.get(0))
            .optional()?)
    }

    pub fn set_note(&self, name: &str, value: Option<&str>) -> Result<()> {
        match value {
            Some(value) => self.change("INSERT OR REPLACE INTO notes VALUES (?, ?)", [name, value]),
            None => self.change("DELETE FROM notes WHERE name = ?", [name]),
        }
    }

    pub fn hashes(&self) -> Result<HashMap<String, (Stamp, Hash)>> {
        let connection = self.connection();
        let mut query = connection.prepare("SELECT path, size, modified, hash FROM hashes")?;
        let rows = query.query_map([], |r| {
            let stamp = Stamp {
                size: r.get(1)?,
                modified: r.get(2)?,
            };
            Ok((r.get(0)?, (stamp, r.get(3)?)))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replaces all hashes.
    pub fn set_hashes<'a>(
        &self,
        hashes: impl Iterator<Item = (&'a String, Stamp, Hash)>,
    ) -> Result<()> {
        let mut connection = self.connection();
        let all = connection.transaction()?;
        all.execute("DELETE FROM hashes", [])?;
        {
            let mut insert = all.prepare("INSERT INTO hashes VALUES (?, ?, ?, ?)")?;
            for (path, stamp, hash) in hashes {
                insert.execute(params![path, stamp.size, stamp.modified, hash])?;
            }
        }
        Ok(all.commit()?)
    }

    pub fn unchecked(&self) -> Result<Vec<(String, ContentsId)>> {
        let connection = self.connection();
        let mut query = connection.prepare("SELECT path, contents FROM unchecked")?;
        let rows = query.query_map([], |r| Ok((r.get(0)?, ContentsId(r.get(1)?))))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_unchecked(&self, path: &str, contents: ContentsId) -> Result<()> {
        self.change(
            "INSERT OR REPLACE INTO unchecked VALUES (?, ?)",
            params![path, contents.0],
        )
    }

    pub fn remove_unchecked(&self, path: &str) -> Result<()> {
        self.change("DELETE FROM unchecked WHERE path = ?", [path])
    }

    pub fn entry(&self, name: &str) -> Result<Option<(ETag, Entry)>> {
        let row: Option<(String, String)> = self
            .connection()
            .prepare_cached("SELECT etag, entry FROM entries WHERE name = ?")?
            .query_row([name], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        row.map(|(etag, entry)| Ok((etag, serde_json::from_str(&entry)?)))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::Deleted;

    #[test]
    fn everything_is_remembered() {
        let folder = crate::files::tests::TestFolder::new();
        let path = folder.0.join("state.db");
        assert!(Database::open(&path).is_err());
        assert!(!path.exists());

        Database::create(&path).unwrap();
        let entry = Entry {
            path: "a".into(),
            hash: [1; 32],
            size: 2,
            modified: 3,
            device: "pc".into(),
            contents: None,
            deleted: Some(Deleted::default()),
        };
        let file = Synced::File {
            hash: [1; 32],
            etag: "1".into(),
        };
        let deleted = Synced::Deleted { etag: "2".into() };
        let followed = Synced::Deleted { etag: "3".into() };
        let stamp = Stamp {
            size: 5,
            modified: -7,
        };
        {
            let db = Database::open(&path).unwrap();
            db.set_entry("f/1", "x", &entry).unwrap();
            db.set_synced("a", &file).unwrap();
            db.set_synced("b", &file).unwrap();
            db.set_synced("b", &deleted).unwrap();
            db.set_synced("c", &file).unwrap();
            db.set_synced("c", &Synced::Never).unwrap();
            db.add_unchecked("a", ContentsId([9; 16])).unwrap();
            db.follow_entry("a", "0", "8").unwrap();
            db.follow_entry("b", "2", "3").unwrap();
            db.set_note("n", Some("1")).unwrap();
            db.set_note("n", Some("2")).unwrap();
            db.set_hashes([(&"a".to_string(), stamp, [4; 32])].into_iter())
                .unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(db.entry("f/1").unwrap(), Some(("x".into(), entry.clone())));
        assert_eq!(db.entries().unwrap()["f/1"], ("x".into(), entry));
        assert_eq!(
            db.synced().unwrap(),
            HashMap::from([("a".into(), file), ("b".into(), followed)])
        );
        assert_eq!(db.hashes().unwrap()["a"], (stamp, [4; 32]));
        assert_eq!(
            db.unchecked().unwrap(),
            [("a".to_string(), ContentsId([9; 16]))]
        );
        assert_eq!(db.note("n").unwrap(), Some("2".into()));
        db.set_note("n", None).unwrap();
        assert_eq!(db.note("n").unwrap(), None);
        db.remove_unchecked("a").unwrap();
        db.forget_entry("f/1").unwrap();
        assert!(db.unchecked().unwrap().is_empty() && db.entries().unwrap().is_empty());
    }
}
