//! Carries out the daily cleanup of the bucket and of the local safety copies.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use futures_util::stream::{self, StreamExt};

use super::{PARALLEL, RemoteState, Syncer};
use crate::crypto::ContentsId;
use crate::engine::cleanup::{self, Cleanup, Pointer, Scan, Time, cleanup};
use crate::entry::Entry;
use crate::remote::Expect;

/// When this device last cleaned up, by its own clock.
const CLEANED: &str = "cleaned";
/// How long local safety copies are kept.
const KEEP_REPLACED: Duration = Duration::from_secs(30 * 24 * 3600);

impl Syncer {
    /// Cleans up if the last time is a day ago.
    pub(super) async fn clean_if_due(&self) -> Result<()> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let last = self.database.note(CLEANED)?.and_then(|t| t.parse().ok());
        // Also cleans up if the clock was set back.
        if last.is_some_and(|last: Time| (last..last + self.times.clean_every).contains(&now)) {
            return Ok(());
        }
        let server = self.clean_bucket().await?;
        // Whichever clock is behind, so that a wrong one removes nothing too early.
        let time = UNIX_EPOCH + Duration::from_secs(now.min(server));
        let limit = chrono::DateTime::<chrono::Local>::from(time - KEEP_REPLACED);
        let folder = self.folder.clone();
        let limit = limit.date_naive();
        tokio::task::spawn_blocking(move || folder.remove_replaced(limit)).await??;
        self.database.set_note(CLEANED, Some(&now.to_string()))
    }

    /// Returns the storage server's time.
    async fn clean_bucket(&self) -> Result<Time> {
        let started = self.remote.time().await?;
        let state = self.list_remote().await?;
        let contents = self.remote.list("c/").await?;
        let scan = scan(started, &state, |entry| self.keys.entry_name(&entry.path));
        let scan = Scan {
            contents: contents
                .iter()
                .filter_map(|c| Some((ContentsId::from_object_name(&c.name)?, c.modified)))
                .collect(),
            ..scan
        };
        let mut results = stream::iter(cleanup(&scan, &self.times.periods))
            .map(|action| self.clean(action))
            .buffer_unordered(PARALLEL);
        let mut first_error = Ok(());
        while let Some(result) = results.next().await {
            first_error = first_error.and(result);
        }
        first_error.map(|()| started)
    }

    async fn clean(&self, action: Cleanup) -> Result<()> {
        match action {
            Cleanup::EndRestore { object_name, etag } => {
                // Only if the entry is still the one that was looked at.
                if let Some((known, mut entry)) = self.database.entry(&object_name)?
                    && known == etag
                {
                    entry.contents = None;
                    // Does not touch what this device last synced: a local file may still
                    // have to follow the delete.
                    self.write_object(&entry, Expect::ETag(&etag)).await?;
                }
            }
            Cleanup::Mark(id) => {
                let name = id.mark_name();
                self.remote.put_if(&name, vec![], Expect::Absent).await?;
            }
            Cleanup::Remove(id) => {
                self.remote.remove(&id.object_name()).await?;
                self.remote.remove(&id.mark_name()).await?;
            }
            Cleanup::RemoveMark(id) => self.remote.remove(&id.mark_name()).await?,
        }
        Ok(())
    }
}

/// Everything the cleanup needs to know, except the contents.
fn scan(started: Time, state: &RemoteState, name: impl Fn(&Entry) -> String) -> Scan {
    let unreadable = state.unreadable.iter().map(|name| cleanup::Entry {
        object_name: name.clone(),
        etag: String::new(),
        modified: started,
        pointer: Pointer::Unknown,
    });
    let entries = state.entries.iter().map(|(path, (etag, entry))| {
        let pointer = match (&entry.deleted, entry.contents_id()) {
            (Some(_), id) => Pointer::Deleted(id),
            (None, Some(id)) => Pointer::File(id),
            // An empty folder.
            (None, None) => Pointer::Deleted(None),
        };
        cleanup::Entry {
            object_name: name(entry),
            etag: etag.clone(),
            // Unknown if it changed while the bucket was read. Then it is new.
            modified: state.modified.get(path).copied().unwrap_or(started),
            pointer,
        }
    });
    Scan {
        started,
        entries: unreadable.chain(entries).collect(),
        marks: state.marked.clone(),
        ..Scan::default()
    }
}
