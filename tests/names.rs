//! A seeded search for false alarms in the name rules.
//!
//! The workload does random file and directory operations, then syncs every
//! file and every directory that exists, each once, in a random order, and
//! pushes one acknowledgement that carries the whole tree. Nothing follows.
//! So every crash state with that acknowledgement is a crash after the last
//! sync, and under every rule the disk must be exactly the tree.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::BTreeMap,
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use outage::{Acks, Budget, Error, Model, Outage, fs};

type Tree = BTreeMap<String, Option<Vec<u8>>>;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn walk(root: &Path) -> std::io::Result<Tree> {
    fn go(root: &Path, dir: &Path, out: &mut Tree) -> std::io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if entry.file_type()?.is_dir() {
                let _ = out.insert(rel, None);
                go(root, &path, out)?;
            } else {
                let _ = out.insert(rel, Some(fs::read(&path)?));
            }
        }
        Ok(())
    }
    let mut out = Tree::new();
    go(root, root, &mut out)?;
    Ok(out)
}

fn dirs_of(tree: &Tree) -> Vec<String> {
    let mut dirs = vec![String::new()];
    dirs.extend(
        tree.iter()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.clone()),
    );
    dirs
}

fn files_of(tree: &Tree) -> Vec<String> {
    tree.iter()
        .filter(|(_, v)| v.is_some())
        .map(|(k, _)| k.clone())
        .collect()
}

fn join(root: &Path, rel: &str) -> PathBuf {
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    }
}

const NAMES: [&str; 4] = ["x", "y", "z", "d"];

fn workload(
    seed: u64,
    steps: usize,
    mid_syncs: bool,
) -> impl FnOnce(&Path, &mut Acks<Tree>) -> std::io::Result<()> {
    move |root, acks| {
        let mut rng = Rng(seed);
        for _ in 0..steps {
            let tree = walk(root)?;
            let dirs = dirs_of(&tree);
            let files = files_of(&tree);
            let dir = dirs[rng.below(dirs.len())].clone();
            let name = NAMES[rng.below(NAMES.len())];
            let target = if dir.is_empty() {
                name.to_owned()
            } else {
                format!("{dir}/{name}")
            };
            // Errors are part of the game: an operation that is refused
            // changed nothing.
            match rng.below(if mid_syncs { 11 } else { 9 }) {
                0 | 1 => {
                    if let Ok(mut f) = fs::File::create(join(root, &target)) {
                        let _ = f.write_all(&vec![rng.next() as u8 | 1; 1 + rng.below(1200)]);
                    }
                }
                2 => {
                    let _ = fs::create_dir(join(root, &target));
                }
                3 | 4 => {
                    // Rename a file or a directory to the target.
                    let all: Vec<&String> = tree.keys().collect();
                    if !all.is_empty() {
                        let from = all[rng.below(all.len())];
                        let _ = fs::rename(join(root, from), join(root, &target));
                    }
                }
                5 => {
                    if !files.is_empty() {
                        let _ = fs::remove_file(join(root, &files[rng.below(files.len())]));
                    }
                }
                6 => {
                    if dirs.len() > 1 {
                        let _ = fs::remove_dir(join(root, &dirs[1 + rng.below(dirs.len() - 1)]));
                    }
                }
                7 => {
                    if !files.is_empty() {
                        let path = join(root, &files[rng.below(files.len())]);
                        if let Ok(mut f) = fs::OpenOptions::new().write(true).open(path) {
                            let at = rng.below(1500) as u64;
                            let _ = f.seek(SeekFrom::Start(at));
                            let _ = f.write_all(&vec![rng.next() as u8 | 1; 1 + rng.below(700)]);
                        }
                    }
                }
                8 => {
                    if !files.is_empty() {
                        let path = join(root, &files[rng.below(files.len())]);
                        if let Ok(f) = fs::OpenOptions::new().write(true).open(path) {
                            let _ = f.set_len(rng.below(1600) as u64);
                        }
                    }
                }
                9 => {
                    if !files.is_empty() {
                        let path = join(root, &files[rng.below(files.len())]);
                        fs::File::open(path)?.sync_all()?;
                    }
                }
                _ => {
                    fs::File::open(join(root, &dir))?.sync_all()?;
                }
            }
        }
        // Sync everything that exists, once each, in a random order.
        let tree = walk(root)?;
        let mut all: Vec<String> = dirs_of(&tree);
        all.extend(files_of(&tree));
        for i in (1..all.len()).rev() {
            let j = rng.below(i + 1);
            all.swap(i, j);
        }
        for rel in &all {
            fs::File::open(join(root, rel))?.sync_all()?;
        }
        acks.push(tree);
        Ok(())
    }
}

fn check(root: &Path, acked: &[Tree]) -> Result<(), String> {
    let found = walk(root).map_err(|e| e.to_string())?;
    let Some(want) = acked.last() else {
        return Ok(());
    };
    if &found == want {
        return Ok(());
    }
    let show = |t: &Tree| -> Vec<String> {
        t.iter()
            .map(|(k, v)| match v {
                None => format!("{k}/"),
                Some(b) => format!("{k}({})", b.len()),
            })
            .collect()
    };
    Err(format!(
        "the disk is {:?}, the synced tree was {:?}",
        show(&found),
        show(want)
    ))
}

/// Runs the search over `seeds` and returns the alarms, the first three in
/// full.
fn search(model: Model, mid_syncs: bool, seeds: std::ops::Range<u64>) -> Vec<String> {
    let mut alarms = Vec::new();
    for seed in seeds {
        let steps = 4 + (seed % 20) as usize;
        let result = Outage::new()
            .model(model)
            .budget(Budget::new(4096, 20_000))
            .without_recovery_crashes()
            .run(workload(seed, steps, mid_syncs), check);
        match result {
            Ok(_) => {}
            Err(Error::Failed(f)) if alarms.len() < 3 => alarms.push(format!(
                "seed {seed}, {steps} steps, syncs on the way {mid_syncs}:\n{f}"
            )),
            Err(Error::Failed(_)) => alarms.push(format!("seed {seed}")),
            Err(e) => panic!("seed {seed}: {e}"),
        }
    }
    alarms
}

/// How many seeds a search tries. Miri gets a handful.
const SEEDS: u64 = if cfg!(miri) { 4 } else { 20_000 };

fn everything_synced_is_durable(model: Model) {
    for mid_syncs in [false, true] {
        let alarms = search(model, mid_syncs, 0..SEEDS);
        assert!(alarms.is_empty(), "{}", alarms.join("\n"));
    }
}

#[test]
fn test_everything_synced_is_durable_under_the_strict_rule() {
    everything_synced_is_durable(Model::strict());
}

#[test]
fn test_everything_synced_is_durable_under_the_ordered_rule() {
    everything_synced_is_durable(Model::ordered());
}

#[test]
fn test_everything_synced_is_durable_under_the_unordered_rule() {
    everything_synced_is_durable(Model::unordered());
}

#[test]
fn test_everything_synced_is_durable_with_stale_bytes_and_small_blocks() {
    let alarms = search(Model::strict().stale(true).block(64), true, 0..SEEDS / 2);
    assert!(alarms.is_empty(), "{}", alarms.join("\n"));
}

// ----- cases the search found, written out -------------------------------------------

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// `x` is replaced by a rename, and the file that replaced it then moves to
/// another directory. When both directories are synced, `x` is gone.
#[test]
fn test_a_replaced_file_does_not_come_back_when_its_replacement_moves_on() {
    for model in [Model::strict(), Model::unordered(), Model::ordered()] {
        for old_is_durable in [true, false] {
            let report = Outage::new()
                .model(model)
                .run(
                    move |dir: &Path, acks: &mut Acks<u8>| {
                        fs::create_dir(dir.join("d"))?;
                        fs::write(dir.join("x"), b"old")?;
                        if old_is_durable {
                            fs::File::open(dir.join("x"))?.sync_all()?;
                            sync_dir(dir)?;
                        }
                        acks.push(1);
                        let mut y = fs::File::create(dir.join("y"))?;
                        y.write_all(b"new")?;
                        y.sync_all()?;
                        fs::rename(dir.join("y"), dir.join("x"))?;
                        fs::rename(dir.join("x"), dir.join("d").join("n"))?;
                        sync_dir(&dir.join("d"))?;
                        sync_dir(dir)?;
                        acks.push(2);
                        std::io::Result::Ok(())
                    },
                    |dir: &Path, acked: &[u8]| {
                        if acked.last() == Some(&2) {
                            if fs::metadata(dir.join("x")).is_ok() {
                                return Err("x is back".to_owned());
                            }
                            let n = fs::read(dir.join("d").join("n")).map_err(|e| e.to_string())?;
                            if n != b"new" {
                                return Err(format!("d/n holds {n:?}"));
                            }
                        }
                        Ok(())
                    },
                )
                .unwrap_or_else(|e| panic!("{model:?}, old file durable {old_is_durable}: {e}"));
            assert!(report.states_checked > 0);
        }
    }
}

/// A file is moved into a directory, removed there, and the directory is
/// removed. Nothing is left to sync but the parents, and that is enough.
#[test]
fn test_a_file_moved_into_a_directory_that_is_then_removed_does_not_come_back() {
    for model in [Model::strict(), Model::unordered(), Model::ordered()] {
        let report = Outage::new()
            .model(model)
            .run(
                |dir: &Path, acks: &mut Acks<u8>| {
                    let data = dir.join("data");
                    fs::create_dir(&data)?;
                    fs::write(data.join("old"), b"old")?;
                    fs::File::open(data.join("old"))?.sync_all()?;
                    sync_dir(&data)?;
                    sync_dir(dir)?;
                    acks.push(1);
                    let trash = dir.join("trash");
                    fs::create_dir(&trash)?;
                    fs::rename(data.join("old"), trash.join("old"))?;
                    fs::remove_file(trash.join("old"))?;
                    fs::remove_dir(&trash)?;
                    sync_dir(&data)?;
                    sync_dir(dir)?;
                    acks.push(2);
                    std::io::Result::Ok(())
                },
                |dir: &Path, acked: &[u8]| {
                    if acked.last() == Some(&2)
                        && fs::metadata(dir.join("data").join("old")).is_ok()
                    {
                        return Err("data/old is back".to_owned());
                    }
                    Ok(())
                },
            )
            .unwrap_or_else(|e| panic!("{model:?}: {e}"));
        assert!(report.states_checked > 0);
    }
}

/// A file moved through a directory that is removed, on to a directory
/// that was never synced, is still somewhere: under its first name.
#[test]
fn test_a_file_moved_on_through_a_removed_directory_is_not_lost() {
    for model in [Model::strict(), Model::unordered(), Model::ordered()] {
        let _ = Outage::new()
            .model(model)
            .run(
                |dir: &Path, acks: &mut Acks<u8>| {
                    for name in ["data", "kept", "through"] {
                        fs::create_dir(dir.join(name))?;
                        sync_dir(&dir.join(name))?;
                    }
                    fs::write(dir.join("data").join("old"), b"old")?;
                    fs::File::open(dir.join("data").join("old"))?.sync_all()?;
                    sync_dir(&dir.join("data"))?;
                    sync_dir(dir)?;
                    acks.push(1);
                    let through = dir.join("through");
                    fs::rename(dir.join("data").join("old"), through.join("old"))?;
                    fs::rename(through.join("old"), dir.join("kept").join("old"))?;
                    fs::remove_dir(&through)?;
                    sync_dir(dir)?;
                    // `kept` is not synced: the file may be under either
                    // name, and is under one of them.
                    acks.push(2);
                    std::io::Result::Ok(())
                },
                |dir: &Path, acked: &[u8]| {
                    if acked.is_empty() {
                        return Ok(());
                    }
                    let found: Vec<&str> = ["data", "through", "kept"]
                        .into_iter()
                        .filter(|name| {
                            fs::read(dir.join(name).join("old")).is_ok_and(|b| b == b"old")
                        })
                        .collect();
                    match found.as_slice() {
                        ["data"] | ["kept"] => Ok(()),
                        ["through"] if acked.len() == 1 => Ok(()),
                        other => Err(format!("the file is in {other:?}")),
                    }
                },
            )
            .unwrap_or_else(|e| panic!("{model:?}: {e}"));
    }
}

// ----- a directory that is removed was empty -----------------------------------------

/// Three durable directories and a durable file `data/old`.
fn three_directories(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    for name in ["data", "kept", "through"] {
        fs::create_dir(dir.join(name))?;
        sync_dir(&dir.join(name))?;
    }
    fs::write(dir.join("data").join("old"), b"old")?;
    fs::File::open(dir.join("data").join("old"))?.sync_all()?;
    sync_dir(&dir.join("data"))?;
    sync_dir(dir)?;
    acks.push(1);
    Ok(())
}

/// The file is under exactly one of the three names.
fn in_one_place(dir: &Path, acked: &[u8]) -> Result<(), String> {
    if acked.is_empty() {
        return Ok(());
    }
    let found: Vec<&str> = ["data", "through", "kept"]
        .into_iter()
        .filter(|name| fs::read(dir.join(name).join("old")).is_ok_and(|b| b == b"old"))
        .collect();
    match found.as_slice() {
        [_one] => Ok(()),
        other => Err(format!("the file is in {other:?}")),
    }
}

type Moves = fn(&Path) -> std::io::Result<()>;

/// A durable file that is moved out of a directory is not lost when the
/// directory is then removed or replaced, whatever was synced on the way
/// and whatever the crash keeps.
#[test]
fn test_a_file_moved_out_of_a_directory_that_is_then_removed_is_not_lost() {
    let cases: [(&str, Moves); 6] = [
        ("moved out, the directory removed, nothing synced", |dir| {
            fs::rename(dir.join("data").join("old"), dir.join("kept").join("old"))?;
            fs::remove_dir(dir.join("data"))
        }),
        ("moved out, the directory replaced by an empty one", |dir| {
            fs::rename(dir.join("data").join("old"), dir.join("kept").join("old"))?;
            fs::rename(dir.join("through"), dir.join("data"))
        }),
        (
            "moved through a directory that was synced with the file in it",
            |dir| {
                let through = dir.join("through");
                fs::rename(dir.join("data").join("old"), through.join("old"))?;
                sync_dir(&through)?;
                fs::rename(through.join("old"), dir.join("kept").join("old"))?;
                fs::remove_dir(&through)?;
                sync_dir(dir)
            },
        ),
        (
            "moved through a directory that was synced after the file left",
            |dir| {
                let through = dir.join("through");
                fs::rename(dir.join("data").join("old"), through.join("old"))?;
                fs::rename(through.join("old"), dir.join("kept").join("old"))?;
                sync_dir(&through)?;
                fs::remove_dir(&through)?;
                sync_dir(dir)
            },
        ),
        (
            "moved through a directory synced by a handle from before its removal",
            |dir| {
                let through = dir.join("through");
                let handle = fs::File::open(&through)?;
                fs::rename(dir.join("data").join("old"), through.join("old"))?;
                fs::rename(through.join("old"), dir.join("kept").join("old"))?;
                fs::remove_dir(&through)?;
                sync_dir(dir)?;
                handle.sync_all()
            },
        ),
        (
            "moved out, the new directory synced before the old one is removed",
            |dir| {
                fs::rename(dir.join("data").join("old"), dir.join("kept").join("old"))?;
                sync_dir(&dir.join("kept"))?;
                fs::remove_dir(dir.join("data"))?;
                sync_dir(dir)
            },
        ),
    ];
    for (what, moves) in cases {
        for model in [Model::strict(), Model::unordered(), Model::ordered()] {
            let report = Outage::new()
                .model(model)
                .run(
                    move |dir: &Path, acks: &mut Acks<u8>| {
                        three_directories(dir, acks)?;
                        moves(dir)?;
                        acks.push(2);
                        std::io::Result::Ok(())
                    },
                    in_one_place,
                )
                .unwrap_or_else(|e| panic!("{what}, {:?}: {e}", model.names()));
            assert!(report.states_checked > 0);
        }
    }
}

/// A directory is moved out of its parent, and the parent is then moved
/// into it. A crash cannot keep the second rename without the first: the
/// two would be inside each other, and everything in them out of reach.
#[test]
fn test_a_directory_moved_into_what_was_its_own_child_stays_in_reach() {
    let cases: [(&str, Moves); 3] = [
        ("nothing synced after the renames", |dir| {
            fs::rename(dir.join("a").join("b"), dir.join("c"))?;
            fs::rename(dir.join("a"), dir.join("c").join("a"))
        }),
        ("the child synced after the renames", |dir| {
            fs::rename(dir.join("a").join("b"), dir.join("c"))?;
            fs::rename(dir.join("a"), dir.join("c").join("a"))?;
            sync_dir(&dir.join("c"))
        }),
        ("the top directory synced between the renames", |dir| {
            fs::rename(dir.join("a").join("b"), dir.join("c"))?;
            sync_dir(dir)?;
            fs::rename(dir.join("a"), dir.join("c").join("a"))
        }),
    ];
    for (what, moves) in cases {
        for model in [Model::strict(), Model::unordered(), Model::ordered()] {
            let report = Outage::new()
                .model(model)
                .run(
                    move |dir: &Path, acks: &mut Acks<u8>| {
                        fs::create_dir(dir.join("a"))?;
                        fs::create_dir(dir.join("a").join("b"))?;
                        fs::write(dir.join("a").join("f"), b"kept")?;
                        fs::File::open(dir.join("a").join("f"))?.sync_all()?;
                        sync_dir(&dir.join("a").join("b"))?;
                        sync_dir(&dir.join("a"))?;
                        sync_dir(dir)?;
                        acks.push(1);
                        moves(dir)?;
                        acks.push(2);
                        std::io::Result::Ok(())
                    },
                    |dir: &Path, acked: &[u8]| {
                        if acked.is_empty() {
                            return Ok(());
                        }
                        let first = fs::read(dir.join("a").join("f")).is_ok_and(|b| b == b"kept");
                        let second =
                            fs::read(dir.join("c").join("a").join("f")).is_ok_and(|b| b == b"kept");
                        if first || second {
                            Ok(())
                        } else {
                            Err("the file is nowhere".to_owned())
                        }
                    },
                )
                .unwrap_or_else(|e| panic!("{what}, {:?}: {e}", model.names()));
            assert!(report.states_checked > 0);
        }
    }
}

/// A directory moves out of its parent into a name that a file had and
/// lost just before, and the parent then moves into it. The sync that
/// makes the second rename durable makes the first durable too, and with
/// it what the top directory did to the name before: the file's removal
/// is not applied after the rename, at the top directory's own sync.
#[test]
fn test_a_rename_made_durable_early_is_not_undone_by_what_its_directory_did_before() {
    for model in [Model::strict(), Model::unordered(), Model::ordered()] {
        let report = Outage::new()
            .model(model)
            .run(
                |dir: &Path, acks: &mut Acks<u8>| {
                    fs::create_dir(dir.join("d"))?;
                    fs::write(dir.join("x"), b"gone")?;
                    fs::remove_file(dir.join("x"))?;
                    fs::create_dir(dir.join("d").join("x"))?;
                    fs::rename(dir.join("d").join("x"), dir.join("x"))?;
                    fs::rename(dir.join("d"), dir.join("x").join("y"))?;
                    let file = dir.join("x").join("y").join("f");
                    fs::write(&file, b"kept")?;
                    fs::File::open(&file)?.sync_all()?;
                    sync_dir(&dir.join("x").join("y"))?;
                    sync_dir(&dir.join("x"))?;
                    sync_dir(dir)?;
                    acks.push(1);
                    std::io::Result::Ok(())
                },
                |dir: &Path, acked: &[u8]| {
                    if acked.is_empty() {
                        return Ok(());
                    }
                    match fs::read(dir.join("x").join("y").join("f")) {
                        Ok(bytes) if bytes == b"kept" => Ok(()),
                        other => Err(format!("x/y/f is {other:?}")),
                    }
                },
            )
            .unwrap_or_else(|e| panic!("{:?}: {e}", model.names()));
        assert!(report.states_checked > 0);
    }
}

/// A durable file leaves a directory two levels down, in two renames, and
/// both directories are then removed. A crash that keeps the removal of
/// the outer one keeps what emptied it: the removal of the inner one, and
/// the renames that took the file out.
#[test]
fn test_a_file_moved_out_of_two_directories_that_are_then_removed_is_not_lost() {
    for model in [Model::strict(), Model::unordered(), Model::ordered()] {
        let report = Outage::new()
            .model(model)
            .budget(Budget::new(256, 20_000))
            .run(
                |dir: &Path, acks: &mut Acks<u8>| {
                    let inner = dir.join("outer").join("inner");
                    fs::create_dir_all(&inner)?;
                    fs::write(inner.join("f"), b"kept")?;
                    fs::File::open(inner.join("f"))?.sync_all()?;
                    sync_dir(&inner)?;
                    sync_dir(&dir.join("outer"))?;
                    sync_dir(dir)?;
                    acks.push(1);
                    fs::rename(inner.join("f"), dir.join("outer").join("g"))?;
                    fs::rename(dir.join("outer").join("g"), dir.join("h"))?;
                    fs::remove_dir(&inner)?;
                    fs::remove_dir(dir.join("outer"))?;
                    acks.push(2);
                    std::io::Result::Ok(())
                },
                |dir: &Path, acked: &[u8]| {
                    if acked.is_empty() {
                        return Ok(());
                    }
                    let places = [
                        dir.join("outer").join("inner").join("f"),
                        dir.join("outer").join("g"),
                        dir.join("h"),
                    ];
                    let found = places
                        .iter()
                        .filter(|p| fs::read(p).is_ok_and(|b| b == b"kept"))
                        .count();
                    if found == 1 {
                        Ok(())
                    } else {
                        Err(format!("the file is in {found} places"))
                    }
                },
            )
            .unwrap_or_else(|e| panic!("{:?}: {e}", model.names()));
        assert!(report.states_checked > 0);
    }
}

/// Directories turned round, with the syncs going from the bottom up, so
/// the renames become durable out of order. The sync that would close a
/// ring of directories makes durable the move that opens it, and the
/// rename it was asked for is not left pending. In the first case that
/// move came after the rename, in the second two of them came before it.
#[test]
fn test_a_sync_from_the_bottom_up_keeps_its_rename_and_opens_the_ring() {
    type Steps = fn(&Path) -> std::io::Result<PathBuf>;
    let cases: [(&str, Steps); 3] = [
        ("the move out came after", |dir| {
            fs::create_dir(dir.join("y"))?;
            fs::create_dir(dir.join("x"))?;
            fs::create_dir(dir.join("x").join("z"))?;
            fs::rename(dir.join("y"), dir.join("x").join("z").join("y"))?;
            fs::rename(dir.join("x").join("z"), dir.join("d"))?;
            fs::rename(dir.join("x"), dir.join("d").join("y").join("d"))?;
            sync_dir(&dir.join("d").join("y").join("d"))?;
            sync_dir(&dir.join("d").join("y"))?;
            sync_dir(&dir.join("d"))?;
            sync_dir(dir)?;
            Ok(dir.join("d").join("y").join("d"))
        }),
        ("two moves out came before", |dir| {
            fs::create_dir(dir.join("d"))?;
            fs::create_dir(dir.join("d").join("d"))?;
            fs::rename(dir.join("d").join("d"), dir.join("y"))?;
            fs::create_dir(dir.join("d").join("y"))?;
            fs::rename(dir.join("d").join("y"), dir.join("y").join("d"))?;
            fs::rename(dir.join("d"), dir.join("y").join("d").join("x"))?;
            sync_dir(&dir.join("y").join("d").join("x"))?;
            sync_dir(&dir.join("y").join("d"))?;
            sync_dir(dir)?;
            sync_dir(&dir.join("y"))?;
            Ok(dir.join("y").join("d").join("x"))
        }),
        ("the renamed directory itself went on", |dir| {
            sync_dir(dir)?;
            fs::create_dir(dir.join("d"))?;
            fs::create_dir(dir.join("d").join("x"))?;
            fs::create_dir(dir.join("d").join("d"))?;
            fs::rename(dir.join("d").join("d"), dir.join("d").join("x"))?;
            fs::rename(dir.join("d").join("x"), dir.join("x"))?;
            fs::rename(dir.join("d"), dir.join("x").join("d"))?;
            sync_dir(&dir.join("x"))?;
            sync_dir(&dir.join("x").join("d"))?;
            sync_dir(dir)?;
            Ok(dir.join("x").join("d"))
        }),
    ];
    for (case, steps) in cases {
        for model in [Model::strict(), Model::unordered(), Model::ordered()] {
            let report = Outage::new()
                .model(model)
                .run(
                    move |dir: &Path, acks: &mut Acks<PathBuf>| {
                        let inner = steps(dir)?;
                        let inner = inner.strip_prefix(dir).map(Path::to_path_buf);
                        acks.push(inner.unwrap_or_default());
                        std::io::Result::Ok(())
                    },
                    |dir: &Path, acked: &[PathBuf]| {
                        let Some(inner) = acked.first() else {
                            return Ok(());
                        };
                        // The innermost directory is there, and empty.
                        match fs::read_dir(dir.join(inner)) {
                            Ok(mut names) => match names.next() {
                                None => Ok(()),
                                Some(name) => Err(format!(
                                    "{} holds {:?}",
                                    inner.display(),
                                    name.map(|n| n.file_name())
                                )),
                            },
                            Err(e) => Err(format!("{}: {e}", inner.display())),
                        }
                    },
                )
                .unwrap_or_else(|e| panic!("{case}, {:?}: {e}", model.names()));
            assert!(report.states_checked > 0);
        }
    }
}
