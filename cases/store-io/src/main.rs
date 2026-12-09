//! store-io's crash scenario, run on outage's kernel backend.
//!
//! ```text
//! store-io-case dry [DIR]
//! store-io-case kernel --fs ext4|xfs --work DIR --mount DIR
//!                      [--subsets N] [--block BYTES] [--second N] [--failures FILE]
//! store-io-case faults --fs ext4|xfs --work DIR --mount DIR
//!                      [--step N] [--second N] [--failures FILE]
//! ```
//!
//! `dry` runs the workload in a plain directory and the check once on what
//! it left: no power cut.
//!
//! `kernel` runs the workload on a real file system over `dm-log-writes`
//! and the check on every state a power cut could have left the device in:
//! after each logged entry, with subsets of the writes still in the
//! device's cache, and with each write torn at a block boundary. Up to
//! `--second` more states (default 4000) come from a second power cut
//! during the writes the check itself does when it opens the store.
//!
//! `faults` runs the workload once for every value it pushes, and makes the
//! device fail right after that push: first every write and flush, then
//! every request. The store has to stop, and what it acknowledged has to be
//! on the device. `--step N` fails after every Nth push only. Each run of
//! the sweep takes up to 40 states from a second power cut, unless
//! `--second` says otherwise.
//!
//! `kernel` and `faults` need Linux, root or passwordless `sudo`, and the
//! `dm-log-writes` and `dm-flakey` modules. The folder's README says what
//! all of this covers.
//!
//! With `--failures FILE`, the report of a crash state that fails goes to
//! that file and only the fact is printed. The CI jobs use it and encrypt
//! the file: a failure here would be a durability bug in a published crate,
//! and that is fixed before it is printed in a public log.
//!
//! The workload and the rules of the check are the ones of store-io's own
//! crash test (`tests/crash.rs` in the 0.6.1 package). What is outage's:
//! the device, the marks, the log reader, the states and the report.

use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::atomic::{AtomicBool, Ordering},
};

use outage::{
    Acks, Budget, Outage,
    kernel::{Fault, FileSystem, Kernel},
};
use store_io::{
    Error, RegionOptions, Store, StoreOptions, Trust,
    submit::{Done, SubmitterConfig, WriteMode},
};

const USAGE: &str = "usage: store-io-case dry [DIR]
       store-io-case kernel --fs ext4|xfs --work DIR --mount DIR \
[--subsets N] [--block BYTES] [--second N] [--failures FILE]
       store-io-case faults --fs ext4|xfs --work DIR --mount DIR \
[--step N] [--second N] [--failures FILE]";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        Some("dry") => dry(args.get(1)),
        Some("kernel") => Options::parse(&args[1..]).and_then(|o| kernel(&o)),
        Some("faults") => Options::parse(&args[1..]).and_then(|o| faults(&o)),
        _ => Err(USAGE.to_owned()),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// The workload and the check once, with no power cut.
fn dry(dir: Option<&String>) -> Result<(), String> {
    let (dir, ours) = match dir {
        Some(dir) => (PathBuf::from(dir), false),
        None => (
            env::temp_dir().join(format!("outage-store-io-{}", std::process::id())),
            true,
        ),
    };
    let result = outage::dry_run(&dir, workload, check);
    if ours {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let pushed = result.map_err(text)?;
    println!(
        "no power cut: the workload pushed {pushed} acknowledgements and attempts, \
         and the check accepts what it left"
    );
    Ok(())
}

/// What `kernel` and `faults` were asked for.
struct Options {
    fs: FileSystem,
    work: PathBuf,
    mount: PathBuf,
    subsets: usize,
    block: u64,
    /// `--second`, when given.
    second: Option<usize>,
    step: usize,
    failures: Option<String>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let (mut fs, mut work, mut mount, mut failures) = (None, None, None, None);
        // 64 subsets for each run of cached writes is the number of
        // store-io's own crash job.
        let (mut subsets, mut block, mut second, mut step) = (64usize, 4096u64, None, 1usize);
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--fs" => fs = Some(value()?.clone()),
                "--work" => work = Some(value()?.clone()),
                "--mount" => mount = Some(value()?.clone()),
                "--subsets" => subsets = value()?.parse().map_err(text)?,
                "--block" => block = value()?.parse().map_err(text)?,
                "--second" => second = Some(value()?.parse::<usize>().map_err(text)?),
                "--step" => step = value()?.parse::<usize>().map_err(text)?.max(1),
                "--failures" => failures = Some(value()?.clone()),
                other => return Err(format!("unknown argument {other}\n{USAGE}")),
            }
        }
        Ok(Self {
            fs: match fs.as_deref() {
                Some("ext4") => FileSystem::Ext4,
                Some("xfs") => FileSystem::Xfs,
                other => return Err(format!("--fs ext4|xfs, not {other:?}")),
            },
            work: work.ok_or("--work DIR is missing")?.into(),
            mount: mount.ok_or("--mount DIR is missing")?.into(),
            subsets,
            block,
            second,
            step,
            failures,
        })
    }

    /// outage's defaults for the device (512 MiB) and its log (2 GiB) are
    /// the sizes store-io's own crash job uses. Writes are torn between
    /// 4096-byte blocks unless `--block` says otherwise.
    fn kernel(&self) -> Kernel {
        Kernel::new(&self.work, &self.mount)
            .file_system(self.fs)
            .subsets(self.subsets)
            .block(self.block)
    }

    /// At most eight subsets or tears at one entry of what the check
    /// writes, `--second` states in all (`second` when it was not given).
    fn outage(&self, kernel: Kernel, second: usize) -> Outage {
        let outage = Outage::new().kernel(kernel);
        match self.second.unwrap_or(second) {
            0 => outage.without_recovery_crashes(),
            states => outage.recovery(Budget::new(8, states)),
        }
    }

    /// A failing state's report goes to the `--failures` file when there is
    /// one, and only the fact is returned.
    fn failed(&self, what: &str, failure: &outage::Failure) -> String {
        match &self.failures {
            Some(path) => match std::fs::write(path, format!("{what}\n{failure}")) {
                Ok(()) => format!("a crash state fails the check; its report is in {path}"),
                Err(e) => format!("a crash state fails the check; {path}: {e}"),
            },
            None => format!("{what}\n{failure}"),
        }
    }
}

/// The workload on a logged device, the check on every crash state.
fn kernel(options: &Options) -> Result<(), String> {
    match options.outage(options.kernel(), 4_000).run(workload, check) {
        Ok(report) => {
            println!("{report}");
            Ok(())
        }
        Err(outage::Error::Failed(failure)) => Err(options.failed("power cut", &failure)),
        Err(other) => Err(text(other)),
    }
}

/// The workload once for each value it pushes (or every `--step`th), on a
/// device that fails right after that push.
fn faults(options: &Options) -> Result<(), String> {
    let plain = options.work.join("no-power-cut");
    let pushes = outage::dry_run(&plain, workload, check);
    let _ = std::fs::remove_dir_all(&plain);
    let pushes = pushes.map_err(text)?;
    type Make = fn(usize) -> Fault;
    let kinds: [(&str, Make); 2] = [
        ("every write and flush fails", Fault::writes),
        ("every request fails", Fault::everything),
    ];
    for (what, make) in kinds {
        let (mut runs, mut states, mut second) = (0usize, 0usize, 0usize);
        for after in (1..=pushes).step_by(options.step) {
            let kernel = options.kernel().fault(make(after));
            // A sweep is many runs: a small share of second power cuts each.
            match options.outage(kernel, 40).run(workload, check) {
                Ok(report) => {
                    runs += 1;
                    states += report.states_checked;
                    second += report.recovery_states_checked;
                }
                Err(outage::Error::Failed(failure)) => {
                    return Err(options.failed(&format!("{what} after push {after}"), &failure));
                }
                Err(other) => return Err(format!("{what} after push {after}: {other}")),
            }
        }
        let which = match options.step {
            1 => format!("one for each of {pushes} pushes"),
            step => format!("one for every {step}th of {pushes} pushes"),
        };
        println!(
            "{what}: {runs} runs, {which}; {states} crash states checked from the failure on, \
             {second} more after a second crash during recovery"
        );
    }
    Ok(())
}

// ----- the workload ------------------------------------------------------------

/// What the workload tells the check. An attempt is pushed before a change
/// that a power cut may leave done or not done; the acknowledgement after
/// it says the change is durable.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ack {
    /// The store and its first three regions exist.
    Created,
    /// Record `i` is durable in the log region at `offset`.
    Record { i: u64, offset: u64 },
    /// The page at `offset` durably holds `record(seed)`.
    Page { offset: u64, seed: u64 },
    /// A slot commit of this value is about to start.
    SlotTry(u64),
    /// The slot durably holds this value.
    Slot(u64),
    /// A change to this region is about to start; it would leave this.
    RegionTry(&'static str, Held),
    /// The region is durably this.
    Region(&'static str, Held),
}

/// What a store holds of a region the workload changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Gone,
    Unavailable,
    /// Served, with this length and generation.
    Served(u64, u64),
}

const RECORD: usize = 4096;

fn record(i: u64) -> Vec<u8> {
    let mut r = vec![0u8; RECORD];
    for (j, b) in r.iter_mut().enumerate() {
        *b = (i as usize * 131 + j * 7) as u8;
    }
    r[..8].copy_from_slice(&i.to_le_bytes());
    r
}

/// A loop device on a virtual machine is not a device store-io will call
/// durable, so the labelled override is used. The case is about crash
/// states, not about how the device is classed.
fn opts() -> StoreOptions {
    StoreOptions {
        trust: Trust {
            override_refusal: true,
            ..Trust::default()
        },
        queues: 2,
        ..StoreOptions::default()
    }
}

/// Durable appends one at a time and in batches, durable page writes, slot
/// commits; regions provisioned, grown, recycled and released; a submitter
/// with durable and plain writes and a store-wide barrier; last, the
/// container cut short and the region that lost its extent repaired away.
fn workload(dir: &Path, acks: &mut Acks<Ack>) -> Result<(), String> {
    let dir = &dir.join("store");
    let store = Store::create(dir, opts()).map_err(text)?;
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Ordering::Relaxed) {
        let path = store.io_path();
        eprintln!(
            "store-io writes through {} ({})",
            path.interface, path.reason
        );
    }
    let wal = store
        .provision_append_region("wal", 8 << 20)
        .map_err(text)?;
    let pages = store
        .provision_page_region("pages", 4 << 20)
        .map_err(text)?;
    let slot = store.provision_slot("manifest").map_err(text)?;
    acks.push(Ack::Created);
    let mut i = 0u64;
    for round in 0..4u64 {
        // Durable appends, one at a time.
        for _ in 0..6 {
            let (pos, _receipt) = wal.append_durable(&record(i)).map_err(text)?;
            acks.push(Ack::Record {
                i,
                offset: pos.offset(),
            });
            i += 1;
        }
        // A batch: many appends, one barrier.
        let mut batch = wal.batch();
        let first = i;
        let mut within = Vec::new();
        for _ in 0..8 {
            within.push(batch.append(&record(i)).map_err(text)?);
            i += 1;
        }
        let (start, _receipt) = batch.commit().map_err(text)?;
        for (k, within) in within.iter().enumerate() {
            acks.push(Ack::Record {
                i: first + k as u64,
                offset: start.offset() + within,
            });
        }
        // Durable page writes, each page written once.
        for p in 0..4u64 {
            let page = round * 4 + p;
            let (offset, seed) = (page * RECORD as u64, 10_000 + page);
            let pos = pages.pos(offset).map_err(text)?;
            let _receipt = pages.write_durable(pos, &record(seed)).map_err(text)?;
            acks.push(Ack::Page { offset, seed });
        }
        // A slot commit: either value may be found until it is acknowledged.
        acks.push(Ack::SlotTry(round));
        let _receipt = slot.commit(&round.to_le_bytes()).map_err(text)?;
        acks.push(Ack::Slot(round));
    }

    // Changes to the region table.
    let small = 256u64 << 10;
    acks.push(Ack::RegionTry("capped", Held::Served(small, 1)));
    let capped = store
        .provision_page_region_with(
            "capped",
            RegionOptions::default().size(small).max_size(1 << 20),
        )
        .map_err(text)?;
    acks.push(Ack::Region("capped", Held::Served(small, 1)));
    // Growth within its capacity: one table write.
    acks.push(Ack::RegionTry("capped", Held::Served(1 << 20, 1)));
    capped.grow(1 << 20).map_err(text)?;
    acks.push(Ack::Region("capped", Held::Served(1 << 20, 1)));
    acks.push(Ack::RegionTry("loose", Held::Served(small, 1)));
    let loose = store.provision_page_region("loose", small).map_err(text)?;
    acks.push(Ack::Region("loose", Held::Served(small, 1)));
    // Growth beyond its capacity: a new extent, the header, the table.
    let grown = small + (2 << 20);
    acks.push(Ack::RegionTry("loose", Held::Served(grown, 1)));
    loose.grow(grown).map_err(text)?;
    if loose.capacity() <= small {
        return Err("loose did not grow by a new extent".to_owned());
    }
    acks.push(Ack::Region("loose", Held::Served(grown, 1)));
    acks.push(Ack::RegionTry("loose", Held::Served(grown, 2)));
    loose.recycle().map_err(text)?;
    acks.push(Ack::Region("loose", Held::Served(grown, 2)));
    acks.push(Ack::RegionTry("capped", Held::Gone));
    capped.release().map_err(text)?;
    acks.push(Ack::Region("capped", Held::Gone));

    // A submitter: durable appends acknowledged one by one, then plain
    // appends made durable by one store-wide barrier.
    let mut sub = store.submitter(SubmitterConfig::default()).map_err(text)?;
    let mut live = BTreeMap::new();
    for k in 0..12u64 {
        let mut buf = sub.take_buf(RECORD).map_err(text)?;
        buf.as_mut_slice().copy_from_slice(&record(i));
        let mode = if k < 6 {
            WriteMode::Durable
        } else {
            WriteMode::Plain
        };
        let pos = sub
            .append(&wal, buf, mode, i)
            .map_err(|refused| text(refused.error))?;
        let _ = live.insert(i, (pos.offset(), mode));
        i += 1;
    }
    let mut plain = Vec::new();
    while !live.is_empty() {
        for done in sub.wait(1).map_err(text)? {
            let (offset, mode) = live
                .remove(&done.tag)
                .ok_or_else(|| format!("a completion for {} that was never sent", done.tag))?;
            if !matches!(done.outcome, Ok(Done::Written(_))) {
                return Err(format!("record {}: {:?}", done.tag, done.outcome));
            }
            if mode == WriteMode::Durable {
                acks.push(Ack::Record {
                    i: done.tag,
                    offset,
                });
            } else {
                plain.push((done.tag, offset));
            }
        }
    }
    sub.barrier_all(u64::MAX)
        .map_err(|refused| text(refused.error))?;
    let mut flushed = false;
    while !flushed {
        for done in sub.wait(1).map_err(text)? {
            if !matches!(done.outcome, Ok(Done::Flushed)) {
                return Err(format!("the barrier: {:?}", done.outcome));
            }
            flushed = true;
        }
    }
    for (i, offset) in plain {
        acks.push(Ack::Record { i, offset });
    }
    drop(sub);

    // A repair. The container is cut short into the extent `loose` grew by
    // (the last space allocated, so the file's tail); the store, reopened
    // for writing, finds `loose` unavailable, and repairs it away.
    drop((wal, pages, slot, loose, store));
    acks.push(Ack::RegionTry("loose", Held::Unavailable));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join(store_io::CONTAINER))
        .map_err(text)?;
    let len = file.metadata().map_err(text)?.len();
    file.set_len(len - (1 << 20)).map_err(text)?;
    file.sync_all().map_err(text)?;
    drop(file);
    acks.push(Ack::Region("loose", Held::Unavailable));
    let store = Store::open_with(dir, opts()).map_err(text)?;
    let unavailable = store.unavailable_regions();
    if unavailable.len() != 1 || unavailable[0].name != "loose" {
        return Err(format!(
            "the cut should make loose unavailable: {unavailable:?}"
        ));
    }
    acks.push(Ack::RegionTry("loose", Held::Gone));
    store.repair_unavailable(unavailable[0].id).map_err(text)?;
    acks.push(Ack::Region("loose", Held::Gone));
    Ok(())
}

// ----- the check ---------------------------------------------------------------

/// One crash state. The store opens read-only and everything acknowledged
/// before the crash holds; then it opens for writing, as a program coming
/// back after a power cut would open it, and everything still holds.
fn check(dir: &Path, acked: &[Ack]) -> Result<(), String> {
    let dir = dir.join("store");
    let store =
        Store::open_readonly(&dir).map_err(|e| format!("it does not open read-only: {e}"))?;
    holds(&store, acked).map_err(|e| format!("opened read-only: {e}"))?;
    drop(store);
    let store =
        Store::open_with(&dir, opts()).map_err(|e| format!("it does not open for writing: {e}"))?;
    holds(&store, acked).map_err(|e| format!("opened for writing: {e}"))
}

/// Every acknowledged record and page reads back byte for byte. The slot
/// holds its last acknowledged value, or the value of a commit attempted
/// after it. Each changed region is as last acknowledged, or as the change
/// attempted after it makes it. No other region is unavailable, and the
/// store is not frozen.
fn holds(store: &Store, acked: &[Ack]) -> Result<(), String> {
    let wal = store
        .append_region("wal")
        .map_err(|e| format!("wal: {e}"))?;
    let pages = store
        .page_region("pages")
        .map_err(|e| format!("pages: {e}"))?;
    let (mut slot_acked, mut slot_tried) = (None, None);
    // Each changed region's acknowledged state (before any: gone), and the
    // state a change attempted after it would make.
    let mut region_acked: BTreeMap<&str, Held> = BTreeMap::new();
    let mut region_tried: BTreeMap<&str, Held> = BTreeMap::new();
    for ack in acked {
        match ack {
            Ack::Created => {}
            Ack::Record { i, offset } => {
                let mut back = vec![0u8; RECORD];
                let _ = wal
                    .read(*offset, &mut back)
                    .map_err(|e| format!("record {i}: {e}"))?;
                if back != record(*i) {
                    return Err(format!("record {i} at {offset} is lost or altered"));
                }
            }
            Ack::Page { offset, seed } => {
                let mut back = vec![0u8; RECORD];
                let pos = pages.pos(*offset).map_err(text)?;
                let _ = pages
                    .read(pos, &mut back)
                    .map_err(|e| format!("page {offset}: {e}"))?;
                if back != record(*seed) {
                    return Err(format!("the page at {offset} is lost or altered"));
                }
            }
            Ack::SlotTry(value) => slot_tried = Some(*value),
            Ack::Slot(value) => slot_acked = Some(*value),
            Ack::RegionTry(name, state) => {
                let _ = region_acked.entry(name).or_insert(Held::Gone);
                let _ = region_tried.insert(name, *state);
            }
            Ack::Region(name, state) => {
                let _ = region_acked.insert(name, *state);
                let _ = region_tried.remove(name);
            }
        }
    }
    if store.frozen() {
        return Err(format!("frozen: {:?}", store.report().metadata));
    }
    let unavailable = store.unavailable_regions();
    for (name, was) in &region_acked {
        let found = if unavailable.iter().any(|u| u.name == *name) {
            Held::Unavailable
        } else {
            match store.page_region(name) {
                Ok(region) => Held::Served(region.len(), region.generation().get()),
                Err(Error::NotFound { .. }) => Held::Gone,
                Err(e) => return Err(format!("region {name}: {e}")),
            }
        };
        if found != *was && region_tried.get(name) != Some(&found) {
            return Err(format!(
                "region {name} is {found:?}: acknowledged {was:?}, attempted {:?}",
                region_tried.get(name)
            ));
        }
    }
    if let Some(other) = unavailable
        .iter()
        .find(|u| !region_acked.contains_key(u.name.as_str()))
    {
        return Err(format!("a region is unavailable: {other:?}"));
    }
    let slot = store.slot("manifest").map_err(|e| format!("slot: {e}"))?;
    let value = slot
        .read()
        .map(|bytes| u64::from_le_bytes(bytes.as_slice().try_into().unwrap_or([0xFF; 8])));
    let allowed =
        value == slot_acked || (value.is_some() && value == slot_tried && slot_tried > slot_acked);
    if !allowed {
        return Err(format!(
            "the slot holds {value:?}: last acknowledged {slot_acked:?}, last attempted {slot_tried:?}"
        ));
    }
    Ok(())
}

/// An error as text.
fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}
