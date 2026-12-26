use super::*;
use crate::engine::{Rng, for_seeds};

const V1: Hash = [1; 32];
const V2: Hash = [2; 32];
const V3: Hash = [3; 32];

fn id(n: u8) -> ContentsId {
    ContentsId([n; 16])
}

fn remote(hash: Hash, etag: &str) -> Remote {
    Remote::File {
        etag: etag.into(),
        hash,
        contents: Some(id(hash[0])),
    }
}

fn deleted(hash: Hash, etag: &str, in_trash: bool) -> Remote {
    Remote::Deleted {
        etag: etag.into(),
        hash,
        contents: in_trash.then(|| id(hash[0])),
        moved_to: None,
    }
}

fn synced(hash: Hash, etag: &str) -> Synced {
    Synced::File {
        hash,
        etag: etag.into(),
    }
}

fn state(local: Local, synced: Synced, remote: Remote) -> State {
    State {
        local,
        synced,
        remote,
    }
}

fn upload(replace: Option<&str>) -> Action {
    Action::Upload {
        replace: replace.map(Into::into),
        reuse: None,
    }
}

const DOWNLOAD: Action = Action::Download { copy_from: None };

/// Every combination of what this device has, remembers, and finds in the bucket.
/// V1 with tag "1" is the synced version.
#[test]
fn every_case() {
    use Action::*;
    let delete_remote = DeleteRemote {
        replace: "1".into(),
        moved_to: None,
    };
    let remotes = [
        Remote::Missing,
        remote(V1, "1"),         // unchanged
        remote(V1, "9"),         // rewritten with equal contents
        remote(V2, "2"),         // edited
        deleted(V1, "d", true),  // deleted, in the trash
        deleted(V1, "d", false), // deleted long ago
        deleted(V2, "d", true),  // edited, then deleted
    ];
    let seen_delete = Synced::Deleted { etag: "d".into() };
    let up = |tag| upload(Some(tag));
    #[rustfmt::skip]
    let table: Vec<(Local, Synced, [Action; 7])> = vec![
        // Never synced: nothing here, V1 here, another file here.
        (Local::Absent, Synced::Never,
            [Nothing, DOWNLOAD, DOWNLOAD, DOWNLOAD, Remember, Remember, Remember]),
        (Local::File(V1), Synced::Never,
            [upload(None), Remember, Remember, KeepBoth, up("d"), up("d"), up("d")]),
        (Local::File(V3), Synced::Never,
            [upload(None), KeepBoth, KeepBoth, KeepBoth, up("d"), up("d"), up("d")]),
        // Synced before: deleted here, unchanged here, edited here, edited the same way.
        (Local::Absent, synced(V1, "1"),
            [Remember, delete_remote, DOWNLOAD, DOWNLOAD, Remember, Remember, Remember]),
        (Local::File(V1), synced(V1, "1"),
            [upload(None), Nothing, Remember, DOWNLOAD, DeleteLocal, DeleteLocal, DeleteLocal]),
        (Local::File(V3), synced(V1, "1"),
            [upload(None), up("1"), up("9"), KeepBoth, up("d"), up("d"), up("d")]),
        (Local::File(V2), synced(V1, "1"),
            [upload(None), up("1"), up("9"), Remember, up("d"), up("d"), up("d")]),
        // The delete was synced before: still absent, or created again.
        (Local::Absent, seen_delete.clone(),
            [Remember, DOWNLOAD, DOWNLOAD, DOWNLOAD, Nothing, Nothing, Nothing]),
        (Local::File(V1), seen_delete,
            [upload(None), Remember, Remember, KeepBoth, up("d"), up("d"), up("d")]),
    ];
    for (local, synced, expected) in table {
        for (remote, expected) in remotes.iter().zip(expected) {
            let s = state(local, synced.clone(), remote.clone());
            assert_eq!(decide(&s, false), expected, "{s:?}");
            let s = state(Local::Unknown, synced.clone(), remote.clone());
            assert_eq!(decide(&s, false), Wait, "{s:?}");
        }
        let s = state(local, synced, Remote::Unknown);
        assert_eq!(decide(&s, false), Wait, "{s:?}");
    }
}

#[test]
fn a_device_that_lost_its_memory_follows_only_recent_deletes() {
    let case = |local, in_trash| {
        let s = state(
            Local::File(local),
            Synced::Never,
            deleted(V1, "d", in_trash),
        );
        decide(&s, true)
    };
    assert_eq!(case(V1, true), Action::DeleteLocal);
    assert_eq!(case(V1, false), upload(Some("d")));
    assert_eq!(case(V2, true), upload(Some("d")));
}

fn files(list: Vec<(&str, State)>) -> BTreeMap<String, State> {
    list.into_iter().map(|(p, s)| (p.into(), s)).collect()
}

fn unchanged(hash: Hash) -> State {
    state(Local::File(hash), synced(hash, "1"), remote(hash, "1"))
}

fn created(hash: Hash) -> State {
    state(Local::File(hash), Synced::Never, Remote::Missing)
}

fn removed(hash: Hash) -> State {
    state(Local::Absent, synced(hash, "1"), remote(hash, "1"))
}

fn steps(plan: &Plan) -> Vec<(&str, &Action)> {
    plan.steps.iter().map(|(p, a)| (p.as_str(), a)).collect()
}

#[test]
fn a_rename_uploads_and_downloads_nothing() {
    let here = plan(
        &files(vec![("old", removed(V1)), ("new", created(V1))]),
        &HashSet::new(),
    );
    let reuse = Action::Upload {
        replace: None,
        reuse: Some(id(1)),
    };
    let delete = Action::DeleteRemote {
        replace: "1".into(),
        moved_to: Some("new".into()),
    };
    assert_eq!(steps(&here), [("new", &reuse), ("old", &delete)]);

    let there = plan(
        &files(vec![
            (
                "old",
                state(Local::File(V1), synced(V1, "1"), deleted(V1, "d", true)),
            ),
            ("new", state(Local::Absent, Synced::Never, remote(V1, "n"))),
        ]),
        &HashSet::new(),
    );
    let copy = Action::Download {
        copy_from: Some("old".into()),
    };
    assert_eq!(
        steps(&there),
        [("new", &copy), ("old", &Action::DeleteLocal)]
    );
}

#[test]
fn opposite_renames_keep_the_file() {
    let moved = |to: &str| Remote::Deleted {
        etag: "d".into(),
        hash: V1,
        contents: Some(id(1)),
        moved_to: Some(to.into()),
    };
    let here = |remote| state(Local::File(V1), synced(V1, "1"), remote);
    let there = |remote| state(Local::Absent, Synced::Never, remote);
    let action = |b: State, a: State| {
        let p = plan(&files(vec![("b", b), ("a", a)]), &HashSet::new());
        p.steps.into_iter().find(|(p, _)| p == "b").unwrap().1
    };
    let back = Action::Upload {
        replace: Some("d".into()),
        reuse: Some(id(1)),
    };
    // Renamed a to b here, while another device renamed b to a.
    assert_eq!(action(here(moved("a")), removed(V1)), back);
    assert_eq!(action(here(moved("a")), there(moved("b"))), back);
    assert_eq!(action(here(moved("a")), there(Remote::Missing)), back);
    // Renamed, then edited or really deleted, while this device was off.
    assert_eq!(
        action(here(moved("a")), there(remote(V2, "2"))),
        Action::DeleteLocal
    );
    assert_eq!(
        action(here(moved("a")), there(deleted(V1, "x", true))),
        Action::DeleteLocal
    );
}

#[test]
fn marked_contents_are_not_reused() {
    let plan = plan(
        &files(vec![("old", removed(V1)), ("new", created(V1))]),
        &HashSet::from([id(1)]),
    );
    assert_eq!(plan.steps[0], ("new".into(), upload(None)));
}

#[test]
fn names_that_clash_are_skipped() {
    // The file that was there first keeps working.
    for (first, second) in [("a.txt", "A.txt"), ("dir", "Dir/file"), ("Dir/file", "dir")] {
        let p = plan(
            &files(vec![(first, unchanged(V1)), (second, created(V2))]),
            &HashSet::new(),
        );
        assert_eq!(p.steps, []);
        assert_eq!(p.skipped, [(second.to_string(), Skipped::Clash)]);
    }
    let p = plan(
        &files(vec![
            ("CON", created(V1)),
            ("../x", state(Local::Absent, Synced::Never, remote(V1, "1"))),
        ]),
        &HashSet::new(),
    );
    assert_eq!(p.steps, []);
    assert_eq!(p.skipped.len(), 2);
}

#[test]
fn empty_folders_are_independent_of_each_other() {
    let folder = |synced, remote| state(Local::File(FOLDER), synced, remote);
    let there = |etag: &str| Remote::File {
        etag: etag.into(),
        hash: FOLDER,
        contents: None,
    };
    let gone = Remote::Deleted {
        etag: "d".into(),
        hash: FOLDER,
        contents: None,
        moved_to: None,
    };
    let p = plan(
        &files(vec![
            (
                "filled/",
                state(Local::Absent, synced(FOLDER, "1"), there("1")),
            ),
            ("filled/a", created(V1)),
            ("gone/", folder(synced(FOLDER, "1"), gone)),
            ("new/", folder(Synced::Never, Remote::Missing)),
            ("other/", folder(synced(FOLDER, "1"), there("1"))),
            ("theirs/", state(Local::Absent, Synced::Never, there("1"))),
        ]),
        &HashSet::new(),
    );
    let delete = Action::DeleteRemote {
        replace: "1".into(),
        moved_to: None,
    };
    assert_eq!(
        steps(&p),
        [
            ("filled/a", &upload(None)),
            ("new/", &upload(None)),
            ("theirs/", &DOWNLOAD),
            ("filled/", &delete),
            ("gone/", &Action::DeleteLocal),
        ]
    );

    // A file on one device, an empty folder of that name on another.
    let p = plan(
        &files(vec![
            ("x", unchanged(V1)),
            ("X/", folder(Synced::Never, Remote::Missing)),
        ]),
        &HashSet::new(),
    );
    assert_eq!(p.skipped, [("X/".to_string(), Skipped::Clash)]);
}

#[test]
fn a_change_of_letter_case_is_a_rename() {
    let here = plan(
        &files(vec![("a.txt", removed(V1)), ("A.txt", created(V1))]),
        &HashSet::new(),
    );
    assert_eq!((here.steps.len(), here.skipped.len()), (2, 0));

    // Windows would otherwise download over the old name, then delete the result.
    let gone = || state(Local::File(V1), synced(V1, "1"), deleted(V1, "d", true));
    let new = || state(Local::Absent, Synced::Never, remote(V1, "n"));
    for (old, name) in [("a.txt", "A.txt"), ("dir", "dir/file"), ("dir/file", "dir")] {
        let there = plan(&files(vec![(old, gone()), (name, new())]), &HashSet::new());
        assert_eq!(there.steps[0], (old.into(), Action::DeleteLocal), "{old}");
        assert_eq!(there.steps[1].0, name);
    }
}

#[test]
fn many_deletes_or_an_emptied_bucket_pause_sync() {
    let many = |n: usize, changed: usize, change: &dyn Fn(Hash) -> State| {
        let list: BTreeMap<String, State> = (0..n)
            .map(|i| {
                let hash = [i as u8 + 1; 32];
                let s = if i < changed {
                    change(hash)
                } else {
                    unchanged(hash)
                };
                (format!("f{i}"), s)
            })
            .collect();
        list
    };
    let pause = |list: &BTreeMap<String, State>| plan(list, &HashSet::new()).pause;
    let gone_there = |h| state(Local::File(h), synced(h, "1"), deleted(h, "d", true));
    let vanished = |h| state(Local::File(h), synced(h, "1"), Remote::Missing);

    let expected = Some(Pause::ManyDeletes {
        deletes: 21,
        files: 40,
    });
    assert_eq!(pause(&many(40, 21, &removed)), expected);
    assert_eq!(pause(&many(40, 21, &gone_there)), expected);
    assert_eq!(pause(&many(40, 20, &removed)), None, "exactly half");
    assert_eq!(pause(&many(19, 19, &removed)), None, "fewer than 20");
    assert!(pause(&many(20, 20, &removed)).is_some());
    assert_eq!(
        pause(&many(40, 40, &vanished)),
        Some(Pause::BucketEmptied {
            missing: 40,
            files: 40
        })
    );

    // Renaming the folder that holds everything is not a mass delete.
    let mut renamed = many(40, 40, &removed);
    for i in 0..40 {
        renamed.insert(format!("new/f{i}"), created([i as u8 + 1; 32]));
    }
    assert_eq!(pause(&renamed), None);
}

// Simulation: several devices edit, rename and delete at random and sync against outdated
// listings. They must end up identical, and every version that no user replaced or deleted
// must still be a file or, very rarely, be restorable from the trash.

const PATHS: [&str; 5] = ["a", "b", "c", "d/e", "d/f"];

#[derive(Default)]
struct Device {
    files: BTreeMap<String, Hash>,
    synced: BTreeMap<String, Synced>,
}

#[derive(Default)]
struct World {
    bucket: BTreeMap<String, Remote>,
    /// Counts versions, tags, contents and conflict copies.
    counter: u32,
    created: HashSet<Hash>,
    ended: HashSet<Hash>,
    reused: usize,
    conflicts: usize,
}

impl World {
    fn number(&mut self) -> u32 {
        self.counter += 1;
        self.counter
    }

    fn user(&mut self, rng: &mut Rng, d: &mut Device) {
        let path = PATHS[rng.below(PATHS.len())].to_string();
        match rng.below(6) {
            0..3 => {
                let mut version = [0; 32];
                version[..4].copy_from_slice(&self.number().to_be_bytes());
                self.created.insert(version);
                self.ended.extend(d.files.insert(path, version));
            }
            3 => self.ended.extend(d.files.remove(&path)),
            _ => {
                let to = PATHS[rng.below(PATHS.len())];
                if !d.files.contains_key(to)
                    && let Some(hash) = d.files.remove(&path)
                {
                    d.files.insert(to.into(), hash);
                }
            }
        }
    }

    fn plan(&self, d: &Device) -> (BTreeMap<String, State>, Plan) {
        let paths: HashSet<&String> = d
            .files
            .keys()
            .chain(d.synced.keys())
            .chain(self.bucket.keys())
            .collect();
        let states = paths
            .into_iter()
            .map(|p| {
                let s = State {
                    local: d.files.get(p).map_or(Local::Absent, |h| Local::File(*h)),
                    synced: d.synced.get(p).cloned().unwrap_or(Synced::Never),
                    remote: self.bucket.get(p).cloned().unwrap_or(Remote::Missing),
                };
                (p.clone(), s)
            })
            .collect();
        let plan = plan(&states, &HashSet::new());
        (states, plan)
    }

    /// Carries out one step as the engine will: conditional writes, and a last look at the
    /// local file.
    fn carry_out(&mut self, d: &mut Device, path: &str, seen: &State, action: &Action) {
        let local = d.files.get(path).map_or(Local::Absent, |h| Local::File(*h));
        if local != seen.local {
            return;
        }
        let tag = match self.bucket.get(path) {
            Some(Remote::File { etag, .. } | Remote::Deleted { etag, .. }) => Some(etag.clone()),
            _ => None,
        };
        let new_tag = format!("t{}", self.number());
        match action {
            Action::Upload { replace, reuse } => {
                let Local::File(hash) = local else {
                    panic!("upload without a file")
                };
                if *replace != tag {
                    return;
                }
                self.reused += usize::from(reuse.is_some());
                let mut fresh = [0; 16];
                fresh[..4].copy_from_slice(&self.number().to_be_bytes());
                let entry = Remote::File {
                    etag: new_tag.clone(),
                    hash,
                    contents: Some(reuse.unwrap_or(ContentsId(fresh))),
                };
                self.bucket.insert(path.into(), entry);
                d.synced.insert(path.into(), synced(hash, &new_tag));
            }
            Action::DeleteRemote { replace, moved_to } => {
                if Some(replace) != tag.as_ref() {
                    return;
                }
                let Some(Remote::File { hash, contents, .. }) = self.bucket.get(path) else {
                    panic!("delete without an entry")
                };
                let record = Remote::Deleted {
                    etag: new_tag.clone(),
                    hash: *hash,
                    contents: *contents,
                    moved_to: moved_to.clone(),
                };
                self.bucket.insert(path.into(), record);
                d.synced
                    .insert(path.into(), Synced::Deleted { etag: new_tag });
            }
            Action::Download { .. } | Action::KeepBoth | Action::DeleteLocal | Action::Remember => {
                if *action == Action::KeepBoth {
                    let when = self.number().to_string();
                    let name = names::conflict_copy(path, "pc", &when, |n| d.files.contains_key(n));
                    let mine = d.files.remove(path).unwrap();
                    d.files.insert(name, mine);
                    self.conflicts += 1;
                }
                if *action == Action::DeleteLocal {
                    d.files.remove(path);
                }
                match &seen.remote {
                    Remote::File { etag, hash, .. } => {
                        if *action != Action::Remember {
                            d.files.insert(path.into(), *hash);
                        }
                        d.synced.insert(path.into(), synced(*hash, etag));
                    }
                    Remote::Deleted { etag, .. } => {
                        d.synced
                            .insert(path.into(), Synced::Deleted { etag: etag.clone() });
                    }
                    _ => {
                        d.synced.remove(path);
                    }
                }
            }
            Action::Nothing | Action::Wait => panic!("not a step"),
        }
    }
}

#[test]
fn devices_end_up_identical_and_lose_nothing() {
    let totals = for_seeds(60_000, |seed| {
        let mut rng = Rng(seed);
        let mut world = World::default();
        let mut devices: Vec<Device> = (0..3).map(|_| Device::default()).collect();
        for _ in 0..12 {
            for _ in 0..rng.below(4) {
                let d = rng.below(3);
                world.user(&mut rng, &mut devices[d]);
            }
            if rng.below(15) == 0 {
                devices[rng.below(3)].synced.clear();
            }
            // Two devices plan from the same listing, then their steps mix.
            let first = rng.below(3);
            let pair = [first, (first + 1 + rng.below(2)) % 3];
            let mut plans = pair.map(|d| {
                let (states, plan) = world.plan(&devices[d]);
                (d, states, plan.steps.into_iter())
            });
            let stop = rng.below(12);
            for _ in 0..stop {
                let (d, states, steps) = &mut plans[rng.below(2)];
                if let Some((path, action)) = steps.next() {
                    if rng.below(8) == 0 {
                        world.user(&mut rng, &mut devices[*d]);
                    }
                    world.carry_out(&mut devices[*d], &path, &states[&path], &action);
                }
            }
        }

        let mut rounds = 0;
        loop {
            let mut quiet = true;
            for d in &mut devices {
                let (states, plan) = world.plan(d);
                assert_eq!(plan.skipped, [], "seed {seed}");
                quiet &= plan.steps.is_empty();
                for (path, action) in plan.steps {
                    world.carry_out(d, &path, &states[&path], &action);
                }
            }
            if quiet {
                break;
            }
            rounds += 1;
            assert!(rounds < 10, "seed {seed} does not settle");
        }

        let stored: BTreeMap<String, Hash> = world
            .bucket
            .iter()
            .filter_map(|(p, r)| match r {
                Remote::File { hash, .. } => Some((p.clone(), *hash)),
                _ => None,
            })
            .collect();
        for d in &devices {
            assert_eq!(d.files, stored, "seed {seed}");
        }
        let mut only_in_trash = 0;
        for version in world.created.difference(&world.ended) {
            if stored.values().any(|h| h == version) {
                continue;
            }
            let restorable = world.bucket.values().any(
                |r| matches!(r, Remote::Deleted { hash, contents: Some(_), .. } if hash == version),
            );
            assert!(restorable, "seed {seed} lost version {version:?}");
            only_in_trash += 1;
        }
        (world.reused, world.conflicts, only_in_trash)
    });
    let reused: usize = totals.iter().map(|t| t.0).sum();
    let conflicts: usize = totals.iter().map(|t| t.1).sum();
    let only_in_trash: usize = totals.iter().map(|t| t.2).sum();
    println!(
        "{} histories, {only_in_trash} versions only in the trash",
        totals.len()
    );

    // Two devices rename a file in opposite directions and one reuses the old name, all
    // before they sync. Rare enough to leave to the trash.
    assert!(only_in_trash * 20_000 <= totals.len());
    assert!(reused > 1000 && conflicts > 1000, "{reused} {conflicts}");
}
