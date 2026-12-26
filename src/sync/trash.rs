//! Lists and restores deleted files.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::Syncer;
use crate::engine::cleanup::Time;
use crate::engine::rules::ETag;
use crate::entry::{Contents, Entry};
use crate::remote::Expect;

/// A deleted file that can be restored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub path: String,
    pub size: u64,
    /// Seconds since 1970, by the storage server's clock.
    pub deleted: Time,
    /// The device that deleted it.
    pub device: String,
    /// Its new name, if it was not deleted but renamed.
    pub renamed_to: Option<String>,
}

/// Where a file went after renames, or None if it was really deleted. That is also the
/// answer if it is not where it should be, so that it can be found in the trash.
fn renamed_to<'a>(
    entries: &'a HashMap<String, (ETag, Entry)>,
    record: &'a Entry,
) -> Option<&'a String> {
    let mut visited = HashSet::from([&record.path]);
    let mut next = record.deleted.as_ref()?.moved_to.as_ref()?;
    while visited.insert(next) {
        match &entries.get(next)?.1.deleted {
            None => return Some(next),
            // Deleted under its new name. The trash shows it there.
            Some(deleted) if deleted.moved_to.is_none() => return Some(next),
            Some(deleted) => next = deleted.moved_to.as_ref()?,
        }
    }
    None
}

impl Syncer {
    /// All files that can be restored, the last deleted first.
    pub async fn trash(&self) -> Result<Vec<Item>> {
        let state = self.list_remote().await?;
        let records = state
            .entries
            .iter()
            .filter(|(_, (_, entry))| entry.deleted.is_some() && entry.contents.is_some());
        let mut items: Vec<Item> = records
            .map(|(path, (_, entry))| Item {
                path: path.clone(),
                size: entry.size,
                deleted: state.modified.get(path).copied().unwrap_or_default(),
                device: entry.device.clone(),
                renamed_to: renamed_to(&state.entries, entry).cloned(),
            })
            .collect();
        items.sort_by(|a, b| (b.deleted, &a.path).cmp(&(a.deleted, &b.path)));
        Ok(items)
    }

    /// Restores files in the bucket. The next sync brings them back to all devices. A path
    /// can also be a folder, for everything deleted in it. Returns the restored paths, and
    /// what failed with the reason.
    pub async fn restore(&self, paths: &[String]) -> Result<(Vec<String>, Vec<(String, String)>)> {
        let state = self.list_remote().await?;
        let in_trash = |path: &str| {
            let entry = state.entries.get(path).map(|(_, entry)| entry);
            entry.is_some_and(|e| e.deleted.is_some() && e.contents.is_some())
        };
        let mut wanted: Vec<String> = Vec::new();
        let mut failed = Vec::new();
        for path in paths {
            let path = path.replace('\\', "/").trim_end_matches('/').to_owned();
            let before = wanted.len();
            if in_trash(&path) {
                wanted.push(path.clone());
            } else {
                let start = format!("{path}/");
                wanted.extend(state.entries.iter().filter_map(|(p, (_, entry))| {
                    let is_inside = p.starts_with(&start) && in_trash(p);
                    (is_inside && renamed_to(&state.entries, entry).is_none()).then(|| p.clone())
                }));
            }
            if wanted.len() == before {
                failed.push((path, "it is not in the trash".into()));
            }
        }
        wanted.sort();
        wanted.dedup();

        let mut restored = Vec::new();
        for path in wanted {
            let (etag, record) = &state.entries[&path];
            let id = record.contents_id().context("no contents")?;
            let is_marked = state.marked.contains_key(&id);
            match self.restore_one(etag, record, is_marked).await {
                Ok(()) => restored.push(path),
                Err(e) => failed.push((path, format!("{e:#}"))),
            }
        }
        Ok((restored, failed))
    }

    async fn restore_one(&self, etag: &str, record: &Entry, is_marked: bool) -> Result<()> {
        let id = record.contents_id().context("no contents")?;
        if !self.remote.exists(&id.object_name()).await? {
            bail!("its contents are missing from the bucket");
        }
        let mut entry = Entry {
            device: self.device.clone(),
            deleted: None,
            ..record.clone()
        };
        // Contents due for removal must not be used again, only copied.
        if is_marked {
            let new = self.send_again(&entry, id, true).await?;
            entry.contents = Some(Contents(new.0));
        } else {
            self.database.add_unchecked(&entry.path, id)?;
        }
        // Does not note the file as synced, because it is not here yet.
        let written = self.write_object(&entry, Expect::ETag(etag)).await?;
        if !is_marked {
            self.check_reused(&entry.path, id).await?;
        }
        if written.is_none() {
            bail!("it was changed at the same moment, please try again");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::Deleted;

    #[test]
    fn renamed_files_are_told_from_deleted_ones() {
        let entry = |path: &str, deleted: Option<Option<&str>>| {
            let entry = Entry {
                path: path.into(),
                hash: [0; 32],
                size: 0,
                modified: 0,
                device: String::new(),
                contents: Some(Contents([0; 16])),
                deleted: deleted.map(|to| Deleted {
                    moved_to: to.map(str::to_owned),
                }),
            };
            (path.to_owned(), (String::new(), entry))
        };
        let entries = HashMap::from([
            entry("file", None),
            entry("deleted", Some(None)),
            entry("once", Some(Some("file"))),
            entry("twice", Some(Some("once"))),
            entry("then deleted", Some(Some("deleted"))),
            entry("lost", Some(Some("nowhere"))),
            entry("round", Some(Some("about"))),
            entry("about", Some(Some("round"))),
        ]);
        let to = |path: &str| renamed_to(&entries, &entries[path].1).map(String::as_str);
        assert_eq!(to("deleted"), None);
        assert_eq!(to("once"), Some("file"));
        assert_eq!(to("twice"), Some("file"));
        assert_eq!(to("then deleted"), Some("deleted"));
        for path in ["lost", "round", "about"] {
            assert_eq!(to(path), None);
        }
    }
}
