//! A seeded search over the name rules that checks at every crash, not
//! only after the last sync.
//!
//! The workload keeps its own picture of the tree. Before each operation it
//! pushes the files that have to exist whatever a crash does: the ones that
//! were durable when everything was last synced and have not been removed
//! or replaced since. Every so often it syncs everything and pushes the
//! whole tree, which the disk then has to equal.
//!
//! Names are never used twice: a create or a rename takes a new name, or
//! replaces what is there. A file that has to exist only moves into a
//! directory that was durable when everything was last synced. So the two
//! losses the crash model does describe, an old name given to a new file
//! and a new directory that is not durable in its parent, cannot happen
//! here, and a file that is missing is a false alarm.
//!
//! Every file holds its own number, so the check can tell the files apart
//! whatever they are called.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
};

use outage::{Acks, Budget, Error, Model, Outage, fs};

type Tree = BTreeMap<String, Option<Vec<u8>>>;

#[derive(Clone, Debug)]
enum Ack {
    Exact(Tree),
    Must(BTreeSet<u32>),
}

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

fn join(root: &Path, rel: &str) -> PathBuf {
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    }
}

fn id_bytes(id: u32) -> Vec<u8> {
    format!("id{id:06}").into_bytes()
}

fn id_of(bytes: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(bytes).ok()?;
    if text.len() != 8 {
        return None;
    }
    text.strip_prefix("id")?.parse().ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Entry {
    File(u32),
    Dir(u32),
}

/// The workload's own picture of the live tree.
struct Shadow {
    live: BTreeMap<String, Entry>,
    next: u32,
    fresh: u32,
    /// Directories that were durable at the last "sync everything".
    durable_dirs: BTreeSet<u32>,
    /// Files that must exist in every crash state.
    must: BTreeSet<u32>,
}

impl Shadow {
    fn new() -> Self {
        Self {
            live: BTreeMap::new(),
            next: 1,
            fresh: 0,
            durable_dirs: BTreeSet::from([0]),
            must: BTreeSet::new(),
        }
    }

    fn dirs(&self) -> Vec<(String, u32)> {
        let mut out = vec![(String::new(), 0)];
        out.extend(self.live.iter().filter_map(|(p, e)| match e {
            Entry::Dir(id) => Some((p.clone(), *id)),
            Entry::File(_) => None,
        }));
        out
    }

    fn durable(&self) -> Vec<(String, u32)> {
        self.dirs()
            .into_iter()
            .filter(|(_, id)| self.durable_dirs.contains(id))
            .collect()
    }

    fn files(&self) -> Vec<(String, u32)> {
        self.live
            .iter()
            .filter_map(|(p, e)| match e {
                Entry::File(id) => Some((p.clone(), *id)),
                Entry::Dir(_) => None,
            })
            .collect()
    }

    fn empty_dirs(&self) -> Vec<(String, u32)> {
        self.dirs()
            .into_iter()
            .filter(|(p, _)| !p.is_empty() && !self.has_children(p))
            .collect()
    }

    fn has_children(&self, dir: &str) -> bool {
        let prefix = format!("{dir}/");
        self.live.keys().any(|k| k.starts_with(&prefix))
    }

    fn fresh_in(&mut self, dir: &str) -> String {
        self.fresh += 1;
        if dir.is_empty() {
            format!("n{}", self.fresh)
        } else {
            format!("{dir}/n{}", self.fresh)
        }
    }

    fn parent_of(path: &str) -> &str {
        path.rsplit_once('/').map_or("", |(dir, _)| dir)
    }

    fn id_of_dir(&self, path: &str) -> u32 {
        if path.is_empty() {
            return 0;
        }
        match self.live.get(path) {
            Some(Entry::Dir(id)) => *id,
            other => panic!("{path} is {other:?}"),
        }
    }

    /// Moves `from` (and what is under it) to `to`.
    fn rename(&mut self, from: &str, to: &str) {
        let entry = self.live.remove(from).unwrap();
        let _ = self.live.remove(to);
        let prefix = format!("{from}/");
        let under: Vec<String> = self
            .live
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for key in under {
            let e = self.live.remove(&key).unwrap();
            let _ = self
                .live
                .insert(format!("{to}/{}", &key[prefix.len()..]), e);
        }
        let _ = self.live.insert(to.to_owned(), entry);
    }
}

#[derive(Clone, Copy, Debug)]
struct Mix {
    /// Renames that replace a file or an empty directory.
    replace: bool,
    /// Directories are renamed too.
    dir_renames: bool,
    /// Directories are removed.
    rmdir: bool,
    /// A handle of a directory is kept and synced later, also after the
    /// directory was removed.
    late_dir_syncs: bool,
}

fn workload(
    seed: u64,
    steps: usize,
    mix: Mix,
) -> impl FnOnce(&Path, &mut Acks<Ack>) -> std::io::Result<()> {
    move |root, acks| {
        let mut rng = Rng(seed);
        let mut sh = Shadow::new();
        let mut kept_handles: Vec<fs::File> = Vec::new();
        let checkpoint = |sh: &mut Shadow, rng: &mut Rng, acks: &mut Acks<Ack>| {
            acks.push(Ack::Must(sh.must.clone()));
            let mut all: Vec<String> = sh.dirs().into_iter().map(|(p, _)| p).collect();
            all.extend(sh.files().into_iter().map(|(p, _)| p));
            for i in (1..all.len()).rev() {
                let j = rng.below(i + 1);
                all.swap(i, j);
            }
            for rel in &all {
                fs::File::open(join(root, rel))?.sync_all()?;
            }
            let tree = walk(root)?;
            acks.push(Ack::Exact(tree));
            sh.durable_dirs = sh.dirs().into_iter().map(|(_, id)| id).collect();
            sh.must = sh.files().into_iter().map(|(_, id)| id).collect();
            std::io::Result::Ok(())
        };
        acks.push(Ack::Must(BTreeSet::new()));
        for _ in 0..steps {
            let dirs = sh.dirs();
            let durable = sh.durable();
            let files = sh.files();
            match rng.below(16) {
                0..=2 => {
                    // A new file, in any directory.
                    let (dir, _) = dirs[rng.below(dirs.len())].clone();
                    let path = sh.fresh_in(&dir);
                    let id = sh.next;
                    sh.next += 1;
                    acks.push(Ack::Must(sh.must.clone()));
                    let mut f = fs::File::create(join(root, &path))?;
                    f.write_all(&id_bytes(id))?;
                    f.sync_all()?;
                    let _ = sh.live.insert(path, Entry::File(id));
                }
                3 => {
                    let (dir, _) = dirs[rng.below(dirs.len())].clone();
                    let path = sh.fresh_in(&dir);
                    let id = sh.next;
                    sh.next += 1;
                    acks.push(Ack::Must(sh.must.clone()));
                    fs::create_dir(join(root, &path))?;
                    let _ = sh.live.insert(path, Entry::Dir(id));
                }
                4..=6 => {
                    // A file to a fresh name in a durable directory.
                    if files.is_empty() || durable.is_empty() {
                        continue;
                    }
                    let (from, _) = files[rng.below(files.len())].clone();
                    let (dir, _) = durable[rng.below(durable.len())].clone();
                    let to = sh.fresh_in(&dir);
                    acks.push(Ack::Must(sh.must.clone()));
                    fs::rename(join(root, &from), join(root, &to))?;
                    sh.rename(&from, &to);
                }
                7 => {
                    // A file over another file whose directory is durable.
                    if !mix.replace || files.len() < 2 {
                        continue;
                    }
                    let (from, _) = files[rng.below(files.len())].clone();
                    let targets: Vec<&(String, u32)> = files
                        .iter()
                        .filter(|(p, _)| {
                            *p != from
                                && sh
                                    .durable_dirs
                                    .contains(&sh.id_of_dir(Shadow::parent_of(p)))
                        })
                        .collect();
                    if targets.is_empty() {
                        continue;
                    }
                    let (to, gone) = targets[rng.below(targets.len())].clone();
                    let _ = sh.must.remove(&gone);
                    acks.push(Ack::Must(sh.must.clone()));
                    fs::rename(join(root, &from), join(root, &to))?;
                    sh.rename(&from, &to);
                }
                8 => {
                    // A directory to a fresh name in a durable directory, or
                    // over an empty directory whose parent is durable.
                    if !mix.dir_renames || dirs.len() < 2 || durable.is_empty() {
                        continue;
                    }
                    let (from, _) = dirs[1 + rng.below(dirs.len() - 1)].clone();
                    let inside = format!("{from}/");
                    let over = mix.replace && rng.below(3) == 0;
                    let to = if over {
                        let targets: Vec<(String, u32)> = sh
                            .empty_dirs()
                            .into_iter()
                            .filter(|(p, _)| {
                                *p != from
                                    && !p.starts_with(&inside)
                                    && sh
                                        .durable_dirs
                                        .contains(&sh.id_of_dir(Shadow::parent_of(p)))
                            })
                            .collect();
                        if targets.is_empty() {
                            continue;
                        }
                        targets[rng.below(targets.len())].0.clone()
                    } else {
                        let targets: Vec<&(String, u32)> = durable
                            .iter()
                            .filter(|(p, _)| *p != from && !p.starts_with(&inside))
                            .collect();
                        if targets.is_empty() {
                            continue;
                        }
                        let dir = targets[rng.below(targets.len())].0.clone();
                        sh.fresh_in(&dir)
                    };
                    acks.push(Ack::Must(sh.must.clone()));
                    fs::rename(join(root, &from), join(root, &to))?;
                    sh.rename(&from, &to);
                }
                9 => {
                    if files.is_empty() {
                        continue;
                    }
                    let (path, id) = files[rng.below(files.len())].clone();
                    let _ = sh.must.remove(&id);
                    acks.push(Ack::Must(sh.must.clone()));
                    fs::remove_file(join(root, &path))?;
                    let _ = sh.live.remove(&path);
                }
                10 | 11 => {
                    let empty = sh.empty_dirs();
                    if !mix.rmdir || empty.is_empty() {
                        continue;
                    }
                    let (path, _) = empty[rng.below(empty.len())].clone();
                    acks.push(Ack::Must(sh.must.clone()));
                    fs::remove_dir(join(root, &path))?;
                    let _ = sh.live.remove(&path);
                }
                12 | 13 => {
                    let (dir, _) = dirs[rng.below(dirs.len())].clone();
                    acks.push(Ack::Must(sh.must.clone()));
                    let handle = fs::File::open(join(root, &dir))?;
                    if mix.late_dir_syncs && rng.below(2) == 0 {
                        kept_handles.push(handle);
                    } else {
                        handle.sync_all()?;
                    }
                }
                14 => {
                    if !mix.late_dir_syncs || kept_handles.is_empty() {
                        continue;
                    }
                    let handle = kept_handles.swap_remove(rng.below(kept_handles.len()));
                    acks.push(Ack::Must(sh.must.clone()));
                    handle.sync_all()?;
                }
                _ => checkpoint(&mut sh, &mut rng, acks)?,
            }
        }
        checkpoint(&mut sh, &mut rng, acks)
    }
}

fn check(root: &Path, acked: &[Ack]) -> Result<(), String> {
    let found = walk(root).map_err(|e| e.to_string())?;
    let mut places: BTreeMap<u32, Vec<&String>> = BTreeMap::new();
    for (path, bytes) in &found {
        if let Some(id) = bytes.as_deref().and_then(id_of) {
            places.entry(id).or_default().push(path);
        }
    }
    if let Some((id, at)) = places.iter().find(|(_, at)| at.len() > 1) {
        return Err(format!("TWICE: file {id} is under {at:?}"));
    }
    let show = |t: &Tree| -> Vec<String> {
        t.iter()
            .map(|(k, v)| match v {
                None => format!("{k}/"),
                Some(b) => format!("{k}({})", String::from_utf8_lossy(b)),
            })
            .collect()
    };
    match acked.last() {
        None => Ok(()),
        Some(Ack::Exact(want)) if &found == want => Ok(()),
        Some(Ack::Exact(want)) => Err(format!(
            "EXACT: the disk is {:?}, the synced tree was {:?}",
            show(&found),
            show(want)
        )),
        Some(Ack::Must(must)) => match must.iter().find(|id| !places.contains_key(id)) {
            None => Ok(()),
            Some(id) => Err(format!(
                "LOST: file {id} is nowhere; the disk is {:?}",
                show(&found)
            )),
        },
    }
}

fn search(model: Model, mix: Mix, seeds: std::ops::Range<u64>) -> Vec<String> {
    let mut alarms = Vec::new();
    let mut kinds: BTreeMap<&'static str, usize> = BTreeMap::new();
    for seed in seeds {
        let steps = 4 + (seed % 24) as usize;
        let result = Outage::new()
            .model(model)
            .budget(Budget::new(4096, 20_000))
            .without_recovery_crashes()
            .run(workload(seed, steps, mix), check);
        match result {
            Ok(_) => {}
            Err(Error::Failed(f)) => {
                let text = f.to_string();
                let kind = ["TWICE", "EXACT", "LOST"]
                    .into_iter()
                    .find(|k| text.contains(k))
                    .unwrap_or("OTHER");
                *kinds.entry(kind).or_default() += 1;
                if alarms.len() < 4 {
                    alarms.push(format!("seed {seed}, {steps} steps, {mix:?}:\n{f}"));
                } else {
                    alarms.push(format!("seed {seed} {kind}"));
                }
            }
            Err(e) => panic!("seed {seed}: {e}"),
        }
    }
    if !alarms.is_empty() {
        alarms.push(format!("kinds: {kinds:?}"));
    }
    alarms
}

/// How many seeds each search tries. Miri gets a couple.
const SEEDS: u64 = if cfg!(miri) { 2 } else { 100 };

fn nothing_durable_is_lost(model: Model, mix: Mix) {
    let alarms = search(model, mix, 0..SEEDS);
    assert!(
        alarms.is_empty(),
        "{} alarms\n{}",
        alarms.len().saturating_sub(1),
        alarms.join("\n")
    );
}

/// Files only: created, moved to new names, removed.
const PLAIN: Mix = Mix {
    replace: false,
    dir_renames: false,
    rmdir: false,
    late_dir_syncs: false,
};

/// Everything: renames that replace, directories moved and removed.
const ALL: Mix = Mix {
    replace: true,
    dir_renames: true,
    rmdir: true,
    late_dir_syncs: false,
};

/// And directories synced through handles opened earlier, also after the
/// directory was removed.
const LATE: Mix = Mix {
    late_dir_syncs: true,
    ..ALL
};

#[test]
fn test_nothing_durable_is_lost_under_the_strict_rule() {
    nothing_durable_is_lost(Model::strict(), PLAIN);
    nothing_durable_is_lost(Model::strict(), ALL);
    nothing_durable_is_lost(Model::strict(), LATE);
}

#[test]
fn test_nothing_durable_is_lost_under_the_unordered_rule() {
    nothing_durable_is_lost(Model::unordered(), PLAIN);
    nothing_durable_is_lost(Model::unordered(), ALL);
    nothing_durable_is_lost(Model::unordered(), LATE);
}

#[test]
fn test_nothing_durable_is_lost_under_the_ordered_rule() {
    nothing_durable_is_lost(Model::ordered(), LATE);
}

#[test]
fn test_nothing_durable_is_lost_with_stale_bytes_and_small_blocks() {
    nothing_durable_is_lost(Model::strict().stale(true).block(4), ALL);
}
