//! Thirty bounded runs whose reports and states are written down.
//!
//! A bounded run is a sample, and `docs/STABILITY-1.0.md` says the sample
//! does not change within a patch release: the same seed, the same states,
//! in the same order. This test holds a release to that. Each run's check
//! takes a fingerprint of every state it is shown (each path and its
//! bytes), in the order it is shown them, and the line the run prints has
//! to be the one in `same_states.txt`.
//!
//! A change that is meant to give other states, in a minor release, writes
//! the file again: `SAME_STATES_PRINT=1 cargo test --test same_states --
//! --nocapture` prints the lines.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::RefCell;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;

use outage::{Acks, Budget, Model, Outage, failpoint, fs};

fn s(e: std::io::Error) -> String {
    e.to_string()
}

#[derive(Clone)]
struct Print(Rc<RefCell<(u64, u64)>>);

impl Print {
    fn new() -> Self {
        Print(Rc::new(RefCell::new((0xcbf2_9ce4_8422_2325, 0))))
    }
    fn eat(&self, bytes: &[u8]) {
        let mut p = self.0.borrow_mut();
        for b in bytes {
            p.0 = (p.0 ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    /// One state: every path under `dir` with its bytes, in name order.
    fn state(&self, dir: &Path, acked: &[u64]) -> Result<(), String> {
        self.0.borrow_mut().1 += 1;
        self.eat(b"\x01state");
        for a in acked {
            self.eat(&a.to_le_bytes());
        }
        self.walk(dir, dir)
    }
    fn walk(&self, root: &Path, dir: &Path) -> Result<(), String> {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(s)?
            .map(|e| e.map(|e| e.path()))
            .collect::<Result<_, _>>()
            .map_err(s)?;
        entries.sort();
        for path in entries {
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            self.eat(b"\x02");
            self.eat(name.as_bytes());
            if fs::metadata(&path).map_err(s)?.is_dir() {
                self.eat(b"\x03dir");
                self.walk(root, &path)?;
            } else {
                let bytes = fs::read(&path).map_err(s)?;
                self.eat(&(bytes.len() as u64).to_le_bytes());
                self.eat(&bytes);
            }
        }
        Ok(())
    }
}

struct Lcg(u64);
impl Lcg {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

type Work = fn(&Path, &mut Acks<u64>, u64) -> Result<(), String>;
type Recover = fn(&Path, u64) -> Result<(), String>;

/// Many small writes nobody syncs, then a sync.
fn burst(dir: &Path, acks: &mut Acks<u64>, shape: u64) -> Result<(), String> {
    let mut f = fs::File::create(dir.join("a")).map_err(s)?;
    f.sync_all().map_err(s)?;
    fs::File::open(dir).map_err(s)?.sync_all().map_err(s)?;
    acks.push(1);
    for i in 0..(120 + shape * 40) {
        f.write_all(&[i as u8; 100]).map_err(s)?;
        if i % 50 == 49 {
            acks.push(2 + i);
        }
    }
    f.sync_all().map_err(s)?;
    acks.push(1000);
    Ok(())
}

/// A small workload whose recovery writes a great deal before it syncs.
fn small(dir: &Path, acks: &mut Acks<u64>, _: u64) -> Result<(), String> {
    let mut f = fs::File::create(dir.join("data")).map_err(s)?;
    f.write_all(&[1u8; 600]).map_err(s)?;
    f.sync_all().map_err(s)?;
    fs::File::open(dir).map_err(s)?.sync_all().map_err(s)?;
    acks.push(1);
    f.write_all(&[2u8; 5000]).map_err(s)?;
    f.sync_all().map_err(s)?;
    acks.push(2);
    Ok(())
}

fn rebuild(dir: &Path, shape: u64) -> Result<(), String> {
    let mut f = fs::File::create(dir.join("rebuilt")).map_err(s)?;
    for i in 0..(90 + shape * 60) {
        f.write_all(&[i as u8; 1024]).map_err(s)?;
        if i == 70 {
            let mut g = fs::File::create(dir.join("other")).map_err(s)?;
            g.write_all(&[5u8; 9000]).map_err(s)?;
        }
    }
    f.sync_all().map_err(s)?;
    Ok(())
}

/// New names with a directory sync after each, renames into place, removals.
fn names(dir: &Path, acks: &mut Acks<u64>, shape: u64) -> Result<(), String> {
    let sync = |d: &Path| fs::File::open(d).and_then(|f| f.sync_all()).map_err(s);
    let sub = dir.join("d");
    fs::create_dir(&sub).map_err(s)?;
    sync(dir)?;
    for i in 0..(6 + shape * 3) {
        let at = if i % 3 == 0 { dir } else { &sub };
        let mut f = fs::File::create(at.join(format!("n{i}"))).map_err(s)?;
        f.write_all(&[i as u8; 700]).map_err(s)?;
        if i % 2 == 0 {
            f.sync_all().map_err(s)?;
        }
        sync(at)?;
        acks.push(i);
        if i % 4 == 1 {
            let mut t = fs::File::create(sub.join("tmp")).map_err(s)?;
            t.write_all(&[0xEE; 300]).map_err(s)?;
            t.sync_all().map_err(s)?;
            fs::rename(sub.join("tmp"), dir.join("current")).map_err(s)?;
            if i % 8 == 1 {
                sync(dir)?;
            }
            acks.push(100 + i);
        }
        if i % 5 == 4 {
            fs::remove_file(at.join(format!("n{i}"))).map_err(s)?;
            let e = dir.join(format!("e{i}"));
            fs::create_dir(&e).map_err(s)?;
            fs::write(e.join("x"), [3u8; 50]).map_err(s)?;
            if i % 10 == 9 {
                fs::remove_file(e.join("x")).map_err(s)?;
                fs::remove_dir(&e).map_err(s)?;
            }
            sync(dir)?;
            sync(&sub)?;
            acks.push(200 + i);
        }
    }
    Ok(())
}

/// A file cut and grown back, a sync that fails, and more writes.
fn failed(dir: &Path, acks: &mut Acks<u64>, shape: u64) -> Result<(), String> {
    let mut f = fs::File::create(dir.join("f")).map_err(s)?;
    f.write_all(&vec![4u8; 40_000]).map_err(s)?;
    f.sync_all().map_err(s)?;
    fs::File::open(dir).map_err(s)?.sync_all().map_err(s)?;
    acks.push(1);
    f.set_len(1000 * shape).map_err(s)?;
    f.set_len(60_000).map_err(s)?;
    {
        let mut scope = failpoint::scope();
        scope.arm(
            "outage.fs.sync",
            failpoint::When::Nth(1),
            failpoint::Action::Error(std::io::ErrorKind::Other),
        );
        let _ = f.sync_all();
    }
    acks.push(2);
    let mut g = fs::OpenOptions::new()
        .write(true)
        .open(dir.join("f"))
        .map_err(s)?;
    g.write_all(&[6u8; 9000]).map_err(s)?;
    g.sync_all().map_err(s)?;
    acks.push(3);
    f.set_len(20_000).map_err(s)?;
    g.write_all(&[7u8; 300]).map_err(s)?;
    {
        let mut scope = failpoint::scope();
        scope.arm(
            "outage.fs.sync",
            failpoint::When::Nth(1),
            failpoint::Action::Error(std::io::ErrorKind::Other),
        );
        let _ = g.sync_all();
    }
    g.write_all(&[8u8; 5000]).map_err(s)?;
    acks.push(4);
    g.sync_all().map_err(s)?;
    acks.push(5);
    Ok(())
}

/// A seeded mix over a few files and two directories.
fn mix(dir: &Path, acks: &mut Acks<u64>, shape: u64) -> Result<(), String> {
    let mut rng = Lcg(shape * 77 + 5);
    let sub = dir.join("s");
    fs::create_dir(&sub).map_err(s)?;
    let place = |n: u64| {
        if n % 2 == 0 {
            dir.join(format!("m{n}"))
        } else {
            sub.join(format!("m{n}"))
        }
    };
    for step in 0..(40 + shape * 10) {
        let n = rng.below(5);
        let path = place(n);
        match rng.below(12) {
            0 => {
                let _ = fs::File::open(dir).and_then(|f| f.sync_all());
            }
            1 => {
                let _ = fs::File::open(&sub).and_then(|f| f.sync_all());
            }
            2 => {
                let _ = fs::rename(&path, place(rng.below(5)));
            }
            3 => {
                let _ = fs::remove_file(&path);
            }
            4 => {
                if let Ok(f) = fs::OpenOptions::new().write(true).open(&path) {
                    let _ = f.set_len(rng.below(6000));
                }
            }
            5 | 6 => {
                if let Ok(f) = fs::OpenOptions::new().write(true).open(&path) {
                    let _ = f.sync_all();
                }
            }
            7 => acks.push(step),
            _ => {
                let mut f = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .map_err(s)?;
                f.write_all(&vec![step as u8; rng.below(3000) as usize + 1])
                    .map_err(s)?;
            }
        }
    }
    acks.push(9999);
    Ok(())
}

/// A recovery that looks, writes a little and syncs.
fn touch(dir: &Path, _: u64) -> Result<(), String> {
    let mut f = fs::File::create(dir.join("recovered")).map_err(s)?;
    f.write_all(&[1u8; 2500]).map_err(s)?;
    fs::write(dir.join("note"), [2u8; 40]).map_err(s)?;
    f.sync_all().map_err(s)?;
    Ok(())
}

/// The lines of this build: one run a line.
fn lines() -> Vec<String> {
    let workloads: [(&str, Work, Recover); 5] = [
        ("burst", burst, touch),
        ("recovery", small, rebuild),
        ("names", names, touch),
        ("failed", failed, touch),
        ("mix", mix, touch),
    ];
    let models: [(&str, Model); 6] = [
        ("strict", Model::strict()),
        ("ordered", Model::ordered()),
        ("unordered", Model::unordered()),
        ("strict, stale bytes", Model::strict().stale(true)),
        ("strict, blocks of 512", Model::strict().block(512)),
        (
            "strict, a failed sync keeps",
            Model::strict().failed_sync_drops(false),
        ),
    ];
    let shape = 1;
    let mut out = Vec::new();
    for (wname, work, recover) in workloads {
        for (mname, model) in &models {
            let print = Print::new();
            let seen = print.clone();
            let outcome = Outage::new()
                .model(*model)
                .budget(Budget::new(16, 300))
                .recovery(Budget::new(8, 200))
                .seed(12)
                .run(
                    move |dir: &Path, acks: &mut Acks<u64>| work(dir, acks, shape),
                    move |dir: &Path, acked: &[u64]| -> Result<(), String> {
                        seen.state(dir, acked)?;
                        recover(dir, shape)
                    },
                );
            let (hash, calls) = *print.0.borrow();
            let r = outcome.unwrap();
            out.push(format!(
                "{wname} | {mname} | {} operations, {} crash points, {} states, {} duplicates | \
                 {} recovery crash points, {} states | {calls} checks, fingerprint {hash:016x}",
                r.operations,
                r.crash_points,
                r.states_checked,
                r.duplicates_skipped,
                r.recovery_crash_points,
                r.recovery_states_checked,
            ));
        }
    }
    out
}

#[test]
#[cfg_attr(miri, ignore = "thirty runs of a few hundred states each")]
fn test_bounded_runs_check_the_states_that_are_written_down() {
    let lines = lines();
    if std::env::var_os("SAME_STATES_PRINT").is_some() {
        for line in &lines {
            println!("{line}");
        }
        return;
    }
    let written: Vec<&str> = include_str!("same_states.txt")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(lines.len(), written.len());
    for (line, written) in lines.iter().zip(written) {
        assert_eq!(
            line, written,
            "a bounded run checked other states than it did before"
        );
    }
}
