//! Compares this device, the bucket and what was last synced, and decides what to do.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::names;
use serde::{Deserialize, Serialize};

use crate::crypto::ContentsId;

#[cfg(test)]
mod tests;

/// SHA-256 of a file's contents.
pub type Hash = [u8; 32];
/// Takes the place of the hash for empty folders.
pub const FOLDER: Hash = [0; 32];
/// The bucket's version tag of an entry.
pub type ETag = String;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Local {
    Absent,
    File(Hash),
    /// Still changing, locked or unreadable. Never treated as absent.
    Unknown,
}

/// What this device last saw on both sides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Synced {
    Never,
    File { hash: Hash, etag: ETag },
    Deleted { etag: ETag },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remote {
    /// No entry and no deletion record.
    Missing,
    File {
        etag: ETag,
        hash: Hash,
        /// None for an empty folder.
        contents: Option<ContentsId>,
    },
    Deleted {
        etag: ETag,
        hash: Hash,
        /// Present while the file can be restored from the trash.
        contents: Option<ContentsId>,
        /// Where the deleting device still had the same contents, as after a rename.
        moved_to: Option<String>,
    },
    /// The entry could not be read or decrypted.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub local: Local,
    pub synced: Synced,
    pub remote: Remote,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// Both sides already agree; only record it as synced.
    Remember,
    /// Write the entry if the bucket still has the version `replace` (None: no entry).
    Upload {
        replace: Option<ETag>,
        /// Contents already in the bucket that the entry can point to.
        reuse: Option<ContentsId>,
    },
    Download {
        /// Another local file with the same contents, to copy instead of downloading.
        copy_from: Option<String>,
    },
    DeleteLocal,
    /// Replace the entry with a deletion record if it still has this version.
    DeleteRemote {
        replace: ETag,
        moved_to: Option<String>,
    },
    /// Rename the local file to a conflict copy, then download.
    KeepBoth,
    /// Leave the file alone until its state is known.
    Wait,
}

/// Decides about one file. `first_sync` is true when this device remembers nothing.
///
/// When in doubt a file is kept: an edit beats a delete, and two edits are both kept.
pub fn decide(state: &State, first_sync: bool) -> Action {
    use {Local as L, Remote as R, Synced as S};

    let upload = |replace: Option<&ETag>| Action::Upload {
        replace: replace.cloned(),
        reuse: None,
    };
    let download = Action::Download { copy_from: None };

    match (&state.local, &state.synced, &state.remote) {
        (L::Unknown, _, _) | (_, _, R::Unknown) => Action::Wait,

        (L::Absent, S::Never, R::Missing) => Action::Nothing,
        (L::Absent, S::File { .. } | S::Deleted { .. }, R::Missing) => Action::Remember,
        (L::Absent, S::Deleted { etag: seen }, R::Deleted { etag, .. }) if seen == etag => {
            Action::Nothing
        }
        (L::Absent, _, R::Deleted { .. }) => Action::Remember,
        // Deleted here. Any newer version in the bucket, even with equal contents, wins.
        (L::Absent, S::File { etag: seen, .. }, R::File { etag, .. }) if seen == etag => {
            Action::DeleteRemote {
                replace: etag.clone(),
                moved_to: None,
            }
        }
        (L::Absent, _, R::File { .. }) => download,

        // No deletion record, so the entry was not deleted by a device: put it back.
        (L::File(_), _, R::Missing) => upload(None),

        (
            L::File(local),
            S::File { hash, etag: seen },
            R::File {
                hash: remote, etag, ..
            },
        ) if local == remote => {
            if hash == remote && seen == etag {
                Action::Nothing
            } else {
                Action::Remember
            }
        }
        (L::File(local), _, R::File { hash: remote, .. }) if local == remote => Action::Remember,
        (L::File(local), S::File { hash, .. }, R::File { .. }) if local == hash => download,
        (
            L::File(_),
            S::File { hash, .. },
            R::File {
                hash: remote, etag, ..
            },
        ) if hash == remote => upload(Some(etag)),
        (L::File(_), _, R::File { .. }) => Action::KeepBoth,

        (L::File(local), S::File { hash, .. }, R::Deleted { .. }) if local == hash => {
            Action::DeleteLocal
        }
        // This device lost its memory and has exactly the file that was deleted. Follow the
        // delete only while the trash can still undo it.
        (
            L::File(local),
            S::Never,
            R::Deleted {
                hash,
                contents: Some(_),
                ..
            },
        ) if first_sync && local == hash => Action::DeleteLocal,
        // Edited here, or created again after the delete.
        (L::File(_), _, R::Deleted { etag, .. }) => upload(Some(etag)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skipped {
    /// The state of the file or its entry is not known right now.
    NotReady,
    /// Some supported platform cannot store this name.
    Name,
    /// Differs from another file only by letter case, or is a file where another device
    /// has a folder.
    Clash,
}

/// Reasons to stop and ask the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pause {
    ManyDeletes {
        deletes: usize,
        files: usize,
    },
    /// Entries are gone without deletion records.
    BucketEmptied {
        missing: usize,
        files: usize,
    },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// In the order to carry out. A step may be skipped if the file changed meanwhile.
    pub steps: Vec<(String, Action)>,
    pub skipped: Vec<(String, Skipped)>,
    pub pause: Option<Pause>,
}

/// Decides about all files at once. `marked` holds contents that are due for removal and
/// must not be reused.
pub fn plan(files: &BTreeMap<String, State>, marked: &HashSet<ContentsId>) -> Plan {
    let first_sync = files.values().all(|s| s.synced == Synced::Never);
    let mut skipped = Vec::new();
    let mut actions = BTreeMap::new();
    for (path, state) in files {
        let action = decide(state, first_sync);
        if matches!(action, Action::Nothing) {
            actions.insert(path.as_str(), action);
        } else if !names::is_portable(path) {
            skipped.push((path.clone(), Skipped::Name));
        } else {
            if action == Action::Wait {
                skipped.push((path.clone(), Skipped::NotReady));
            }
            actions.insert(path, action);
        }
    }

    follow_moves(files, &mut actions);
    for path in clashes(files, &actions) {
        if !matches!(actions[path.as_str()], Action::Nothing | Action::Wait) {
            actions.insert(files.get_key_value(&path).unwrap().0, Action::Wait);
            skipped.push((path, Skipped::Clash));
        }
    }

    let pause = pause(files, &actions);
    add_shortcuts(files, marked, &mut actions);

    let downloads: HashSet<String> = actions
        .iter()
        .filter(|(_, a)| matches!(a, Action::Download { .. }))
        .map(|(p, _)| names::fold(p))
        .collect();
    // Make copies before deletes, unless the deleted file is in the way of a download.
    let order = |path: &str, action: &Action| match action {
        Action::DeleteLocal if in_the_way(path, &downloads) => 0,
        Action::Remember | Action::KeepBoth | Action::Upload { .. } => 1,
        Action::Download { .. } => 2,
        _ => 3,
    };
    let mut steps: Vec<(String, Action)> = actions
        .into_iter()
        .filter(|(_, a)| !matches!(a, Action::Nothing | Action::Wait))
        .map(|(p, a)| (p.to_owned(), a))
        .collect();
    steps.sort_by_key(|(p, a)| order(p, a));
    skipped.sort_by(|a, b| a.0.cmp(&b.0));
    Plan {
        steps,
        skipped,
        pause,
    }
}

/// Whether a file exists once the action is done.
fn remains(state: &State, action: &Action) -> bool {
    match action {
        Action::DeleteLocal | Action::DeleteRemote { .. } => false,
        Action::Upload { .. } | Action::Download { .. } | Action::KeepBoth => true,
        Action::Nothing | Action::Remember => state.local != Local::Absent,
        Action::Wait => state.local != Local::Absent || matches!(state.remote, Remote::File { .. }),
    }
}

/// Notes in each deletion record where the file went, and undoes local deletes of files
/// that went nowhere. That happens when two devices rename a file in opposite directions:
/// each sees only that its new name was deleted.
fn follow_moves(files: &BTreeMap<String, State>, actions: &mut BTreeMap<&str, Action>) {
    let mut on_disk: HashMap<Hash, &str> = HashMap::new();
    for (path, action) in actions.iter() {
        // All empty folders look the same, so nothing says where one went.
        if let Local::File(hash) = files[*path].local
            && !names::is_folder(path)
        {
            let known = on_disk.entry(hash).or_insert(path);
            if remains(&files[*path], action) {
                *known = path;
            }
        }
    }
    for (path, action) in actions.iter_mut() {
        if let (Action::DeleteRemote { moved_to, .. }, Synced::File { hash, .. }) =
            (action, &files[*path].synced)
        {
            *moved_to = on_disk.get(hash).map(|p| p.to_string());
        }
    }

    // The next place to look, or None if the trail ends in a file or a real delete.
    let next = |path: &str| -> Result<Option<String>, ()> {
        let state = files.get(path).ok_or(())?;
        match (actions.get(path), &state.remote) {
            (Some(Action::DeleteRemote { moved_to, .. }), _) => Ok(moved_to.clone()),
            (Some(action), _) if remains(state, action) => Ok(None),
            (_, Remote::Deleted { moved_to, .. }) => Ok(moved_to.clone()),
            _ => Err(()),
        }
    };
    let went_nowhere = |path: &str| {
        let mut place = path.to_owned();
        for _ in 0..=files.len() {
            match next(&place) {
                Ok(Some(to)) if to != path => place = to,
                Ok(None) => return false,
                _ => return true,
            }
        }
        true
    };
    let keep: Vec<&str> = actions
        .iter()
        .filter(|(path, action)| {
            **action == Action::DeleteLocal && !names::is_folder(path) && went_nowhere(path)
        })
        .map(|(path, _)| *path)
        .collect();
    for path in keep {
        if let Remote::Deleted { etag, .. } = &files[path].remote {
            let upload = Action::Upload {
                replace: Some(etag.clone()),
                reuse: None,
            };
            actions.insert(path, upload);
        }
    }
}

fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(at, _)| &path[..at])
}

fn clashes(files: &BTreeMap<String, State>, actions: &BTreeMap<&str, Action>) -> HashSet<String> {
    let mut by_fold: HashMap<String, Vec<&str>> = HashMap::new();
    for (path, action) in actions {
        if remains(&files[*path], action) {
            by_fold.entry(names::fold(path)).or_default().push(path);
        }
    }
    let mut found = HashSet::new();
    for (fold, paths) in &by_fold {
        if paths.len() > 1 {
            found.extend(paths.iter().map(|p| p.to_string()));
        }
        for file in parents(fold).filter_map(|p| by_fold.get(p)) {
            found.extend(paths.iter().chain(file).map(|p| p.to_string()));
        }
    }
    found
}

/// Whether the file has the place of a download: the same name in other letter case, a
/// folder's name, or a place inside a file's name.
fn in_the_way(path: &str, downloads: &HashSet<String>) -> bool {
    let fold = names::fold(path);
    let as_folder = format!("{fold}/");
    downloads.contains(&fold)
        || parents(&fold).any(|p| downloads.contains(p))
        || downloads.iter().any(|d| d.starts_with(&as_folder))
}

fn pause(files: &BTreeMap<String, State>, actions: &BTreeMap<&str, Action>) -> Option<Pause> {
    let known: Vec<(&String, &State, Hash)> = files
        .iter()
        .filter(|(p, _)| !names::is_folder(p))
        .filter_map(|(p, s)| match s.synced {
            Synced::File { hash, .. } => Some((p, s, hash)),
            _ => None,
        })
        .collect();
    let too_many = |n: usize| n >= 20 && n * 2 > known.len();

    let missing = known
        .iter()
        .filter(|(_, s, _)| s.remote == Remote::Missing)
        .count();
    if too_many(missing) {
        return Some(Pause::BucketEmptied {
            missing,
            files: known.len(),
        });
    }

    // A renamed file is deleted under its old name, but its contents remain.
    let mut remaining = HashSet::new();
    for (path, action) in actions {
        let state = &files[*path];
        if remains(state, action) {
            if let Local::File(hash) = state.local {
                remaining.insert(hash);
            }
            if let Remote::File { hash, .. } = state.remote {
                remaining.insert(hash);
            }
        }
    }
    let deletes = known
        .iter()
        .filter(|(p, _, hash)| {
            matches!(
                actions.get(p.as_str()),
                Some(Action::DeleteLocal | Action::DeleteRemote { .. })
            ) && !remaining.contains(hash)
        })
        .count();
    too_many(deletes).then_some(Pause::ManyDeletes {
        deletes,
        files: known.len(),
    })
}

/// Finds contents that need no transfer, as after a rename or copy.
fn add_shortcuts(
    files: &BTreeMap<String, State>,
    marked: &HashSet<ContentsId>,
    actions: &mut BTreeMap<&str, Action>,
) {
    let mut in_bucket = HashMap::new();
    let mut on_disk = HashMap::new();
    for (path, state) in files {
        if names::is_folder(path) {
            continue;
        }
        if let Remote::File {
            hash,
            contents: Some(contents),
            ..
        }
        | Remote::Deleted {
            hash,
            contents: Some(contents),
            ..
        } = state.remote
            && !marked.contains(&contents)
        {
            in_bucket.insert(hash, contents);
        }
        if let Local::File(hash) = state.local {
            on_disk.insert(hash, path);
        }
    }
    for (path, action) in actions {
        let state = &files[*path];
        match action {
            Action::Upload { reuse, .. } => {
                if let Local::File(hash) = state.local {
                    *reuse = in_bucket.get(&hash).copied();
                }
            }
            Action::Download { copy_from } => {
                if let Remote::File { hash, .. } = state.remote {
                    *copy_from = on_disk.get(&hash).map(|p| p.to_string());
                }
            }
            _ => {}
        }
    }
}
