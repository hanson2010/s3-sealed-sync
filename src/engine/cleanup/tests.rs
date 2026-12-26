use std::collections::BTreeMap;

use super::*;
use crate::engine::{Rng, for_seeds};

fn id(n: u8) -> ContentsId {
    ContentsId([n; 16])
}

fn entry(name: &str, modified: Time, pointer: Pointer) -> Entry {
    Entry {
        object_name: name.into(),
        etag: "e".into(),
        modified,
        pointer,
    }
}

const NOW: Time = 1000 * DAY;
const KEEP_DELETED: Time = PERIODS.keep_deleted;
const KEEP_NEW: Time = PERIODS.keep_new;
const KEEP_MARKED: Time = PERIODS.keep_marked;

fn cleanup(scan: &Scan) -> Vec<Cleanup> {
    super::cleanup(scan, &PERIODS)
}

#[test]
fn deleted_files_can_be_restored_for_30_days() {
    let at = |age| Scan {
        started: NOW,
        entries: vec![entry("f/x", NOW - age, Pointer::Deleted(Some(id(1))))],
        contents: HashMap::from([(id(1), 0)]),
        marks: HashMap::new(),
    };
    assert_eq!(cleanup(&at(KEEP_DELETED - 1)), []);
    let end = Cleanup::EndRestore {
        object_name: "f/x".into(),
        etag: "e".into(),
    };
    assert_eq!(cleanup(&at(KEEP_DELETED)), [end]);
}

#[test]
fn unused_contents_are_marked_then_removed() {
    let at = |uploaded, mark: Option<Time>| {
        cleanup(&Scan {
            started: NOW,
            entries: vec![entry("f/x", 0, Pointer::File(id(2)))],
            contents: HashMap::from([(id(1), uploaded), (id(2), 0)]),
            marks: mark.map(|m| (id(1), m)).into_iter().collect(),
        })
    };
    assert_eq!(at(NOW - KEEP_NEW + 1, None), []);
    assert_eq!(at(NOW - KEEP_NEW, None), [Cleanup::Mark(id(1))]);
    assert_eq!(at(0, Some(NOW - KEEP_MARKED + 1)), []);
    assert_eq!(at(0, Some(NOW - KEEP_MARKED)), [Cleanup::Remove(id(1))]);
}

#[test]
fn used_contents_stay_even_if_marked() {
    for pointer in [Pointer::File(id(1)), Pointer::Deleted(Some(id(1)))] {
        let scan = Scan {
            started: NOW,
            entries: vec![entry("f/x", NOW, pointer)],
            contents: HashMap::from([(id(1), 0)]),
            marks: HashMap::from([(id(1), 0)]),
        };
        assert_eq!(cleanup(&scan), []);
    }
}

#[test]
fn one_unreadable_entry_stops_cleanup() {
    let scan = Scan {
        started: NOW,
        entries: vec![
            entry("f/x", 0, Pointer::Deleted(Some(id(2)))),
            entry("f/y", 0, Pointer::Unknown),
        ],
        contents: HashMap::from([(id(1), 0), (id(2), 0)]),
        marks: HashMap::from([(id(1), 0), (id(3), 0)]),
    };
    assert_eq!(cleanup(&scan), []);
}

#[test]
fn leftover_marks_are_removed() {
    let scan = Scan {
        started: NOW,
        marks: HashMap::from([(id(1), NOW)]),
        ..Scan::default()
    };
    assert_eq!(cleanup(&scan), [Cleanup::RemoveMark(id(1))]);
}

// Simulation: devices write, copy, restore and delete entries while others clean up. Every
// request is a separate step, the steps mix at random, and any device may sleep for days
// between two of them.

const SLOTS: usize = 4;

#[derive(Clone, Copy)]
struct Slot {
    etag: u32,
    modified: Time,
    pointer: Pointer,
}

#[derive(Default)]
struct Bucket {
    now: Time,
    counter: u32,
    entries: BTreeMap<usize, Slot>,
    contents: HashMap<ContentsId, Time>,
    marks: HashMap<ContentsId, Time>,
    removed: usize,
    corrected: usize,
}

impl Bucket {
    fn etag(&self, slot: usize) -> Option<u32> {
        self.entries.get(&slot).map(|s| s.etag)
    }

    /// Conditional write. Returns the new tag.
    fn write(&mut self, slot: usize, expected: Option<u32>, pointer: Pointer) -> Option<u32> {
        if self.etag(slot) != expected {
            return None;
        }
        self.counter += 1;
        let written = Slot {
            etag: self.counter,
            modified: self.now,
            pointer,
        };
        self.entries.insert(slot, written);
        Some(self.counter)
    }

    fn upload(&mut self) -> ContentsId {
        self.counter += 1;
        let mut bytes = [0; 16];
        bytes[..4].copy_from_slice(&self.counter.to_be_bytes());
        self.contents.insert(ContentsId(bytes), self.now);
        ContentsId(bytes)
    }

    fn apply(&mut self, action: Cleanup) {
        match action {
            Cleanup::EndRestore { object_name, etag } => {
                let slot = object_name.parse().unwrap();
                self.write(slot, etag.parse().ok(), Pointer::Deleted(None));
            }
            Cleanup::Mark(id) => {
                self.marks.entry(id).or_insert(self.now);
            }
            Cleanup::Remove(id) => {
                self.removed += usize::from(self.contents.remove(&id).is_some());
            }
            Cleanup::RemoveMark(id) => {
                self.marks.remove(&id);
            }
        }
    }
}

/// What a device does next.
enum Task {
    Upload(usize),
    /// Point `slot` at the contents another entry (or its own deletion record) points to.
    Reuse {
        slot: usize,
        from: usize,
    },
    Write {
        slot: usize,
        expected: Option<u32>,
        id: ContentsId,
        /// When this device uploaded the contents. None if they were in the bucket already.
        uploaded: Option<Time>,
    },
    LookForMark {
        slot: usize,
        etag: u32,
        id: ContentsId,
    },
    LookForContents {
        slot: usize,
        etag: u32,
        id: ContentsId,
        marked: bool,
    },
    Correct {
        slot: usize,
        etag: u32,
    },
    Delete(usize),
    Scan {
        scan: Scan,
        next: usize,
    },
    Clean(Vec<Cleanup>),
}

/// Carries out one request and returns the rest of the task.
fn step(b: &mut Bucket, task: Task, check: bool) -> Option<Task> {
    match task {
        Task::Upload(slot) => {
            let expected = b.etag(slot);
            let id = b.upload();
            let uploaded = Some(b.now);
            Some(Task::Write {
                slot,
                expected,
                id,
                uploaded,
            })
        }
        Task::Reuse { slot, from } => {
            let expected = b.etag(slot);
            match b.entries.get(&from)?.pointer {
                Pointer::File(id) | Pointer::Deleted(Some(id)) if !b.marks.contains_key(&id) => {
                    let uploaded = None;
                    Some(Task::Write {
                        slot,
                        expected,
                        id,
                        uploaded,
                    })
                }
                _ => None,
            }
        }
        Task::Write {
            slot,
            expected,
            id,
            uploaded,
        } => {
            let etag = b.write(slot, expected, Pointer::File(id))?;
            let is_new = uploaded.is_some_and(|t| b.now - t <= KEEP_NEW / 2);
            (check && !is_new).then_some(Task::LookForMark { slot, etag, id })
        }
        Task::LookForMark { slot, etag, id } => {
            let marked = b.marks.contains_key(&id);
            Some(Task::LookForContents {
                slot,
                etag,
                id,
                marked,
            })
        }
        Task::LookForContents {
            slot,
            etag,
            id,
            marked,
        } => (!is_usable(marked, b.contents.contains_key(&id)))
            .then_some(Task::Correct { slot, etag }),
        Task::Correct { slot, etag } => {
            b.corrected += 1;
            let id = b.upload();
            let expected = Some(etag);
            let uploaded = Some(b.now);
            Some(Task::Write {
                slot,
                expected,
                id,
                uploaded,
            })
        }
        Task::Delete(slot) => {
            if let Some(Slot {
                etag,
                pointer: Pointer::File(id),
                ..
            }) = b.entries.get(&slot).copied()
            {
                b.write(slot, Some(etag), Pointer::Deleted(Some(id)));
            }
            None
        }
        // One entry at a time, so entries can change behind the scan's back.
        Task::Scan { mut scan, next } => {
            if next == 0 {
                scan.started = b.now;
            }
            if next < SLOTS {
                if let Some(s) = b.entries.get(&next) {
                    scan.entries.push(Entry {
                        object_name: next.to_string(),
                        etag: s.etag.to_string(),
                        modified: s.modified,
                        pointer: s.pointer,
                    });
                }
                let next = next + 1;
                return Some(Task::Scan { scan, next });
            }
            scan.contents = b.contents.clone();
            scan.marks = b.marks.clone();
            Some(Task::Clean(cleanup(&scan)))
        }
        Task::Clean(mut actions) => {
            b.apply(actions.pop()?);
            Some(Task::Clean(actions))
        }
    }
}

fn new_scan() -> Task {
    Task::Scan {
        scan: Scan::default(),
        next: 0,
    }
}

/// Runs one random history. Returns the bucket, and whether every file has its contents.
fn simulate(seed: u64, check: bool) -> (Bucket, bool) {
    let mut rng = Rng(seed);
    let mut b = Bucket::default();
    let mut tasks: Vec<Task> = Vec::new();
    let mut asleep: Vec<(usize, Task)> = Vec::new();
    for round in 0..400 {
        for i in (0..asleep.len()).rev() {
            if asleep[i].0 <= round {
                tasks.push(asleep.swap_remove(i).1);
            }
        }

        if tasks.len() < 5 {
            let slot = rng.below(SLOTS);
            tasks.push(match rng.below(8) {
                0 | 1 => Task::Upload(slot),
                2..5 => Task::Reuse {
                    slot,
                    from: rng.below(SLOTS),
                },
                5 => Task::Delete(slot),
                _ => new_scan(),
            });
        }
        let task = tasks.swap_remove(rng.below(tasks.len()));
        if let Some(rest) = step(&mut b, task, check) {
            if rng.below(12) == 0 {
                asleep.push((round + 20 + rng.below(150), rest));
            } else {
                tasks.push(rest);
            }
        }
        b.now += match rng.below(10) {
            0 => rng.below(60) as Time * HOUR,
            1 => rng.below(40) as Time * HOUR / 4,
            _ => 1,
        };
    }
    tasks.extend(asleep.into_iter().map(|(_, task)| task));
    while let Some(task) = tasks.pop() {
        tasks.extend(step(&mut b, task, check));
    }
    let complete = b.entries.values().all(|s| match s.pointer {
        Pointer::File(id) => b.contents.contains_key(&id),
        _ => true,
    });
    (b, complete)
}

#[test]
fn cleanup_never_takes_contents_of_a_file() {
    let totals = for_seeds(30_000, |seed| {
        let (mut b, complete) = simulate(seed, true);
        assert!(complete, "seed {seed} removed contents in use");
        let totals = (b.removed, b.corrected);

        // Left alone, the bucket ends with exactly what the files need.
        for _ in 0..8 {
            b.now += 31 * DAY;
            let mut task = Some(new_scan());
            while let Some(t) = task {
                task = step(&mut b, t, true);
            }
        }
        let used: HashSet<ContentsId> = b
            .entries
            .values()
            .filter_map(|s| match s.pointer {
                Pointer::File(id) => Some(id),
                _ => None,
            })
            .collect();
        assert!(used.iter().all(|id| b.contents.contains_key(id)));
        assert_eq!(b.contents.len(), used.len(), "seed {seed} left waste");
        // A mark on contents in use stays, which only prevents further reuse.
        assert!(b.marks.keys().all(|id| used.contains(id)));
        totals
    });
    let removed: usize = totals.iter().map(|t| t.0).sum();
    let corrected: usize = totals.iter().map(|t| t.1).sum();

    assert!(removed > 1000 && corrected > 100, "{removed} {corrected}");
}

/// Shows that the simulation can find the mistake the rules prevent.
#[test]
fn without_the_check_after_writing_contents_are_lost() {
    let complete = for_seeds(30_000, |seed| simulate(seed, false).1);
    let lost = complete.iter().filter(|complete| !**complete).count();
    println!("{lost} histories lost contents");
    assert!(lost > 10);
}
