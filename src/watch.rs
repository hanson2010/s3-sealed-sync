//! Notices changes in the synced folder.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::engine::names::{self, OWN_FOLDER};
use crate::sync::Times;

/// Changes that are not synced yet.
#[derive(Default)]
pub struct Changes {
    pending: Mutex<Pending>,
    /// Called on every change.
    pub noticed: Notify,
}

#[derive(Default)]
struct Pending {
    /// When each path last changed. An empty path stands for unknown ones.
    paths: HashMap<String, Instant>,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Changes {
    fn pending(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(&self, path: String) {
        let now = Instant::now();
        let mut pending = self.pending();
        pending.paths.insert(path, now);
        pending.first.get_or_insert(now);
        pending.last = Some(now);
        drop(pending);
        self.noticed.notify_one();
    }

    /// When to sync: once nothing changes any more, but also not too late.
    pub fn due(&self, times: &Times) -> Option<Instant> {
        let pending = self.pending();
        let (first, last) = (pending.first?, pending.last?);
        Some((last + times.quiet).min(first + times.longest_wait))
    }

    /// Forgets the changes that the sync starting now will see. Files that are still being
    /// changed are left for later.
    pub fn start_sync(&self, times: &Times) {
        let mut pending = self.pending();
        pending.paths.retain(|_, at| at.elapsed() < times.quiet);
        if pending.paths.is_empty() {
            pending.first = None;
            pending.last = None;
        } else {
            pending.first = Some(Instant::now());
        }
    }

    /// Paths that changed a moment ago.
    pub fn busy(&self, times: &Times) -> HashSet<String> {
        self.pending()
            .paths
            .iter()
            .filter(|(path, at)| !path.is_empty() && at.elapsed() < times.quiet)
            .map(|(path, _)| path.clone())
            .collect()
    }
}

/// The path as the bucket knows it. None for the program's own files.
fn relative(root: &Path, path: &Path) -> Option<String> {
    let Ok(path) = path.strip_prefix(root) else {
        return Some(String::new());
    };
    let parts: Option<Vec<&str>> = path.iter().map(|part| part.to_str()).collect();
    let parts = parts.unwrap_or_default();
    match parts.first() {
        Some(first) if names::fold(first) == OWN_FOLDER => None,
        _ => Some(parts.join("/")),
    }
}

/// Watches until the result is dropped.
pub fn watch(root: PathBuf, changes: Arc<Changes>) -> Result<RecommendedWatcher> {
    let folder = root.clone();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
        let Ok(event) = event else {
            // Some changes were missed.
            changes.add(String::new());
            return;
        };
        // Reading files, as each sync does, is no change.
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        if event.paths.is_empty() || event.need_rescan() {
            changes.add(String::new());
        }
        for path in &event.paths {
            if let Some(path) = relative(&root, path) {
                changes.add(path);
            }
        }
    })?;
    watcher.watch(&folder, RecursiveMode::Recursive)?;
    Ok(watcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::tests::TestFolder;
    use std::time::Duration;

    #[tokio::test]
    async fn changes_are_noticed_but_not_the_programs_own() {
        let test = TestFolder::new();
        let root = test.0.clone();
        std::fs::create_dir_all(root.join(OWN_FOLDER)).unwrap();
        std::fs::create_dir_all(root.join("docs/deep")).unwrap();
        let changes = Arc::new(Changes::default());
        let _watcher = watch(root.clone(), changes.clone()).unwrap();
        let times = Times::NORMAL;

        std::fs::write(root.join(OWN_FOLDER).join("state.db"), "x").unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(changes.due(&times).is_none(), "{:?}", changes.busy(&times));

        std::fs::write(root.join("docs/deep/ü.txt"), "x").unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(changes.busy(&times).contains("docs/deep/ü.txt"));
        assert!(changes.due(&times).unwrap() > Instant::now());

        // Still changing, so it is kept for the next sync.
        changes.start_sync(&times);
        assert!(changes.due(&times).is_some());
        tokio::time::sleep(times.quiet).await;
        assert!(changes.busy(&times).is_empty());
        assert!(changes.due(&times).unwrap() <= Instant::now());
        changes.start_sync(&times);
        assert!(changes.due(&times).is_none());
    }

    #[tokio::test]
    async fn constant_changes_do_not_hold_up_a_sync() {
        let changes = Changes::default();
        let times = Times::NORMAL;
        changes.add("log".into());
        let first = Instant::now();
        changes.pending().last = Some(first + Duration::from_secs(60));
        assert!(changes.due(&times).unwrap() <= first + times.longest_wait);
    }
}
