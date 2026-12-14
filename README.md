<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>outage</b>
    <br>
    <sub>
        <sup>CRASH-CONSISTENCY TEST KIT FOR STORAGE CODE</sup>
    </sub>
</h1>

<p align="center">
    <a href="https://crates.io/crates/outage"><img src="https://img.shields.io/crates/v/outage.svg" alt="Crates.io"></a>
    <a href="https://crates.io/crates/outage" alt="Download"><img alt="Crates.io Downloads" src="https://img.shields.io/crates/d/outage?color=%230099ff"></a>
    <a href="https://docs.rs/outage"><img src="https://docs.rs/outage/badge.svg" alt="Documentation"></a>
    <a href="https://github.com/jamesgober/outage/actions"><img alt="GitHub CI" src="https://github.com/jamesgober/outage/actions/workflows/ci.yml/badge.svg"></a>
    <a href="https://github.com/rust-lang/rfcs/blob/master/text/2495-min-rust-version.md"><img alt="MSRV" src="https://img.shields.io/badge/MSRV-1.85%2B-blue"></a>
    <a href="#license"><img src="https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-blue.svg" alt="License"></a>
</p>

<p align="center">
    <b>Cut the power at every point of a storage workload, and check what the store promised.</b>
    <br>
    <i>A test-time tool. It is never part of a release build.</i>
</p>

<br>

<p>
    A storage engine says "this is durable" and returns. Whether that is true depends on which writes it synced, in which order, and whether it synced the directory after a rename. Code that gets one of these wrong passes every ordinary test, because ordinary tests never lose power. The data is lost months later, on someone else's machine.
</p>

<p>
    <strong>outage</strong> records what a workload does to the disk, builds the disk states a power cut could leave behind, and runs the store's own recovery on each one. It checks a single rule: everything the store acknowledged before the crash is still there and intact. When a state breaks the rule, the report names the crash point, the writes that were lost, and how to check that one state again.
</p>

<p>
    It has two backends behind one API. The in-process backend runs on Linux, macOS and Windows with no root, no FUSE and no kernel module: the code under test does its file operations through a module shaped like <code>std::fs</code>. The kernel backend runs the unmodified code on a real ext4 or XFS file system over a <code>dm-log-writes</code> device on Linux.
</p>

---

## Features

### **Crash states**
- **Lost writes** - a write that was never synced can vanish, whole.
- **Torn writes** - a write that covers several blocks can reach the disk in part, at any block boundary.
- **Reordering** - a later write can survive where an earlier one did not, when they are different blocks.
- **Lost names** - a created, renamed or removed name is durable only when its directory is synced (or, under the weaker rule, at the next sync of anything).
- **Names in any order** - under the unordered rule a directory keeps any of its pending name changes, a later one without an earlier one. For file systems that order nothing.
- **A file that ends inside a write** - a write that grows a file over several blocks can leave it longer than before and shorter than the write made it.
- **Old bytes in a grown file** - with `Model::stale(true)`, where a file grew and the bytes were lost, the place can read as what was there before instead of zeroes.
- **A sync that fails** - the blocks it was to write are dropped, as Linux does, and a later sync that succeeds does not settle them.
- **Every crash point** - between any two recorded operations, from the first acknowledgement on.
- **A second crash, during recovery** - when the check writes to the disk (a store's recovery usually does), those writes are cut as well and the check runs again on what a second power cut leaves.

### **Exploration**
- **Bounded by default** - at most 64 states per crash point and 20,000 checks per run; crash points with fewer states are checked in full. A total too small for the run is spread over every crash point, not spent on the first ones.
- **Exhaustive mode** - every state the model allows, for small workloads. The report says whether the run was exhaustive.
- **Repeatable** - the states depend only on the recorded operations and a seed. A failure names one state by number and `replay` checks it alone.
- **Reduced failures** - the first failure is at the earliest failing crash point explored, cut down to the losses that are needed for it.
- **Recovery has its own budget** - 16 states per crash point inside recovery and 20,000 checks per run by default, spread evenly over the workload's crash states. A check that only reads costs nothing more.

### **Two backends**
- **In process** - a simulated disk with written-down rules. Works wherever Rust does.
- **Kernel** - a real file system on `dm-log-writes`: the device after every logged write, flush and FUA write, subsets of the writes still cached before each flush, and writes torn between blocks. io_uring, direct I/O and memory maps included, because nothing is replaced.
- **A second crash there too** - each state that passes is mounted through a log of its own, and what the store writes while it recovers, once the file system has mounted, is cut the same way.
- **A device that fails** - `Fault::writes(n)` and `Fault::everything(n)` make the device refuse requests from the workload's nth acknowledgement on (`dm-flakey`, `dm-error`). A store that reports success after a failed sync is caught.

### **Failpoints**
- **Named points** - `outage::failpoint::hit("name")?` in the code under test; a test arms it to return an error on the nth hit. Points fire in the workload and stay quiet in the check.
- **No shared state between tests** - a point is armed for the arming thread unless the test asks for a process-wide scope.
- **Disk errors the same way** - the simulated disk reaches `outage.fs.write`, `outage.fs.sync` and the others before every operation.

### **Reliability & Safety**
- **No unsafe code** - `#![forbid(unsafe_code)]`.
- **No dependencies** - nothing is added to the test build of the crate under test but outage itself.

---

## **Why outage?**

### **The model is written down**
A crash test is only as good as its idea of what a crash does. outage's in-process rules fit on one page (below, and in [docs/CRASH-MODEL.md](docs/CRASH-MODEL.md)), each with what it leaves out. One of them is tighter than "any subset of unsynced writes": a block holds what it held at some moment, so a later write to a block never survives without the earlier writes to that same block. No page cache or drive cache writes a block back that way, and a test that generates such states reports bugs that cannot happen.

### **One import, not a rewrite**
The code under test keeps calling `fs::File::create`, `fs::rename`, `file.sync_all()`. Under a cfg that only the crash tests set, `fs` is `outage::fs` instead of `std::fs`. Paths outside a simulated disk go to the real file system, so the same build still passes the crate's ordinary tests.

### **A real kernel when it matters**
The simulated disk follows what POSIX promises, which is less than most file systems do. The kernel backend shows what one kernel and one file system actually did with the same workload, and it is the only way to test code whose I/O does not go through `std::fs`.

### **What already exists**
Being fair to the alternatives:
- [`turmoil-fs`](https://crates.io/crates/turmoil-fs) simulates a file system inside turmoil simulations, with a seeded crash per run. If your code already runs under turmoil, use it. outage has no async runtime, runs on Windows, and explores many states per crash point.
- [`unsynced`](https://crates.io/crates/unsynced) records operations through a wrapper or strace and enumerates subsets of unsynced operations, and it crashes during recovery as outage does since 0.2. Recording through strace needs no change to the code under test, which outage's in-process backend cannot offer.
- [`powercut`](https://crates.io/crates/powercut) builds one state per acknowledgement on the real file system, which works for code that cannot be shimmed.
- ALICE (OSDI 2014), CrashMonkey (OSDI 2018) and LazyFS (VLDB 2024) are the research tools this follows; none is a Rust library.
- For failpoints alone, [`fail`](https://crates.io/crates/fail) is the established crate.

---

<br>

## Installation

outage goes into the crate under test behind a cfg, so that a normal build does not contain it:

```toml
[target.'cfg(outage)'.dependencies]
outage = "0.9"

[lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ['cfg(outage)'] }
```

In each file that touches the file system:

```rust
#[cfg(not(outage))]
use std::fs;
#[cfg(outage)]
use outage::fs;
```

Run the crash tests with the cfg set:

```bash
RUSTFLAGS="--cfg outage" cargo test --test crash
```

Without the flag, the crate compiles the same `std::fs` calls it always did, and outage is not in its dependency graph (`cargo tree -e normal` shows it only with the flag).

A crate that only wants the kernel backend, or that tests stores written directly against `outage::fs`, can use a plain `[dev-dependencies]` entry instead.

---

<br>

## Quick Start

```rust
use std::io::Write;
use outage::fs;

// A log that appends a record, syncs the file, and only then reports it.
let report = outage::check(
    // The workload: drive the store, push what it acknowledged.
    |dir, acks| {
        let mut log = fs::File::create(dir.join("log"))?;
        fs::File::open(dir)?.sync_all()?; // make the new name durable
        for record in 1u8..=4 {
            log.write_all(&[record; 8])?;
            log.sync_data()?;
            acks.push(record); // "record is durable"
        }
        std::io::Result::Ok(())
    },
    // The check: reopen on a crash state, verify what was acknowledged before it.
    |dir, acked: &[u8]| {
        let bytes = fs::read(dir.join("log")).map_err(|e| e.to_string())?;
        for record in acked {
            let at = (usize::from(*record) - 1) * 8;
            if bytes.get(at..at + 8) != Some(&[*record; 8][..]) {
                return Err(format!("record {record} is gone"));
            }
        }
        Ok(())
    },
)
.unwrap();
println!("{report}");
```

```text
10 crash states checked at 10 crash points (14 operations, 4 acknowledgements, 9 duplicates skipped, every state of the model, seed 0)
```

Remove the `log.sync_data()?;` line and the same test fails:

```text
outage: a crash state fails the check
  the check said:  record 1 is gone
  crash point:     just after operation 3 of 10 (ack #0)
  acknowledged:    1 before the crash
  rules:           512-byte blocks; a name is durable when its directory is synced
  the crash took:
    - operation 2: write log @0 +8 (its bytes did not reach the disk)
  recorded operations up to the crash:
       0  create log                                   durable
       1  sync directory .
       2  write log @0 +8                              pending, LOST
       3  ack #0
  check it again:  Outage::new().seed(0).replay(Replay::new(3, 0))
                   (the state as first found, before it was reduced;
                   add this run's model and budgets if it set any)
```

Both outputs are what `cargo run --example quick_start` prints.

### **A crash during recovery**

A store that repairs itself when it is opened writes while it recovers, and a second power cut can interrupt that. The check above only reads, so there is nothing to cut. When the check does write, outage records those operations, cuts them the same way, and runs the check again on each state a second crash could leave.

`cargo run --example planted_bugs` includes a store whose recovery folds a journal into a data file and empties the journal before it has synced the data. Every crash state of its workload passes, because recovery that runs to its end leaves nothing wrong. The second crash finds it:

```text
outage: a crash during recovery leaves a state that fails the check
  the check said:  value 100 was acknowledged and is gone
  first crash:     just after operation 7 of 17 (ack #0)
  acknowledged:    1 before the crash
  rules:           512-byte blocks; a name is durable when its directory is synced
  the first crash took: nothing that was pending
  recovery ran on that state and the check passed; then a second crash cut recovery
  second crash:    just after recovery operation 1 of 4 (set_len journal to 0)
  the second crash took:
    - recovery operation 0: write data @0 +16 (its bytes did not reach the disk)
  recorded operations up to the first crash:
       0  create data                                  durable
       1  sync data
       2  create journal                               durable
       3  sync journal
       4  sync directory .
       5  write journal @0 +24                         durable
       6  sync journal
       7  ack #0
  recovery's operations up to the second crash:
       0  write data @0 +16                            pending, LOST
       1  set_len journal to 0                         pending, reached the disk
  check it again:  Outage::new().seed(0).replay(Replay::new(7, 0).during_recovery(1, 4))
                   (the state as first found, before it was reduced;
                   add this run's model and budgets if it set any)
```

This is on by default. `Outage::recovery(Budget)` sizes it and `Outage::without_recovery_crashes()` turns it off.

### **Choosing the rules, the budget and the seed**

```rust
use outage::{Budget, Model, Outage};

let result = Outage::new()
    .model(Model::strict().block(4096)) // 4096-byte blocks, strict names
    .budget(Budget::exhaustive())       // every state; small workloads only
    .recovery(Budget::exhaustive())     // and every second crash during recovery
    .seed(7)
    .run(workload, check);
```

`Model::ordered()` is the rule for code that has no way to sync a directory. That includes anything built on the standard library on Windows, where opening a directory as a file is refused.

### **The kernel backend**

```rust
use outage::{Outage, kernel::{FileSystem, Kernel}};

// Linux, root or passwordless sudo, the dm-log-writes module.
let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage")
    .file_system(FileSystem::Ext4)
    .subsets(64);
let result = Outage::new().kernel(kernel).run(workload, check);
```

The workload and the check are the same closures; they receive the mount point.

A device that fails instead of losing power:

```rust
use outage::{Outage, kernel::{Fault, Kernel}};

// Every write and flush is refused from the fourth acknowledgement on.
let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").fault(Fault::writes(4));
let result = Outage::new().kernel(kernel).run(workload, check);
```

The workload may return an error once the device has failed. What is checked is that everything acknowledged by then is on the device.

Where there is no `dm-log-writes` (macOS, Windows, most containers), `outage::dry_run(dir, workload, check)` runs those two closures once in a real directory with no crash. It shows that they agree, and nothing more.

### **Failpoints**

```rust
// In the code under test, behind the same cfg:
#[cfg(outage)]
outage::failpoint::hit("compaction.before_rename")?;

// In a test:
use outage::failpoint::{self, Action, When};
let mut scope = failpoint::scope();
scope.arm("compaction.before_rename", When::Nth(2), Action::Error(std::io::ErrorKind::Other));
scope.arm("outage.fs.sync", When::From(5), Action::Error(std::io::ErrorKind::Other));
```

---

## The crash model

### In process

Every recorded operation takes effect at once for the running code and stays pending until a sync covers it. A crash can happen between any two recorded operations. Then:

| | Rule |
|---|---|
| **Blocks** | A file is a sequence of blocks (512 bytes by default). Each block independently keeps the first few of the pending operations that touch it: none, all, or any prefix. A block never has a later write without the earlier writes to that same block. |
| **Length** | A file's length is what it was after some prefix of its pending operations, chosen apart from its blocks, or a length part-way through one write that grew it, at a block boundary. Bytes inside the length that no surviving write covers read as zero. |
| **Stale bytes** (`Model::stale(true)`) | Where a file grew and the bytes written there were lost, the place can also read as what was on the device before: the file's own bytes from before it was cut shorter, or noise. Old records that come back whole are what a store that reuses a file has to survive. |
| **File sync** | `sync_all` and `sync_data` make that file's bytes and length durable, and nothing else. The two are not told apart. |
| **A sync that fails** | A failpoint can fail a sync. The blocks it was to write are then dropped: on the disk or not, and no later sync settles them unless they are written again. Linux does this. A store that syncs again and carries on is caught. `Model::failed_sync_drops(false)` keeps them pending instead. |
| **Names, strict** (default) | A create, rename or removal is durable only when its directory is synced (a rename between directories: the destination). Each directory keeps a prefix, in order, of its pending name changes. A rename is one change. A file whose name did not survive is gone, whatever was synced through its handle. |
| **Names, ordered** | All pending name changes form one sequence; any sync makes the earlier ones durable; a crash keeps a prefix of the rest. |
| **Names, unordered** | As strict, and a directory keeps any of its pending name changes, a later one without an earlier one included. For file systems that order nothing. |
| **Recovery** | The operations the check does on a crash state follow the same rules, with that state as the durable disk. A second crash can come after any of its writes, length changes or name changes. One level: the recovery after the second crash is not cut again. |

The strict rule is what POSIX promises and no more. Many file systems do more, so a failure found under it may not reproduce on your machine. It is still code relying on something no standard promises, and the standard advice (sync the directory) fixes it.

### Kernel

Whatever the kernel and the file system did. The states are the device after every logged entry, the device with only some of the writes that were still cached before a flush, applied in log order, and the device with a write cut short between two 4096-byte blocks. Each state that passes is then mounted through a second log, and what the check writes once the mount has finished is cut the same way: a second crash, during the store's recovery. The file system's own journal replay runs whole in every state. With `Kernel::fault` the device fails part-way instead, and the states are those from the failure on.

### What outage does not tell you

- Whether a drive honours a flush. A device that acknowledges a flush and then loses the data is found only by cutting real power to real hardware.
- Anything about I/O that bypasses `outage::fs` in the in-process backend: memory maps, io_uring, IOCP, direct I/O through raw handles, writes by another process. Use the kernel backend for those.
- `Path::exists`, `Path::is_dir` and `Path::metadata` call `std::fs` directly and never see a simulated disk. Use `fs::exists` and `fs::metadata`.
- What APFS or NTFS do. There is no real-file-system backend for macOS or Windows: the in-process backend runs there, and `dry_run` runs a kernel-backend test's workload and check with no crash.
- Bit rot, misdirected writes, tears inside a block (set the block size to 1 for those), another file's bytes in a grown file, hard links, permissions and file locks.
- More than one crash during recovery. Both backends cut recovery once.
- A device that fails one request in many, or one sector. A fault on the kernel backend is the whole device from one moment on.
- Thread interleavings. Operations are recorded in the order the disk saw them; a multi-threaded workload may record a different order on another run. The states of one recorded order are repeatable from the seed.
- A minimal workload. The report gives the earliest failing crash point and the fewest losses at it; outage cannot remove operations from the middle of what the store did.

---

## **Status**

**Current Version:** `0.9.2`, the beta. Every public name was read again for 0.9, and the ones that changed are in the [0.9.0 release notes](docs/release/v0.9.0.md). From here to `1.0.0` the API changes only for a defect: the [API reference](docs/API.md#what-is-settled) says which, and [what 1.0 would freeze](docs/STABILITY-1.0.md) says how each open call was settled and what 1.0 still waits for.

**What has been run, and where** (as of this version):
- **In-process backend, failpoints, `outage::fs`**: CI runs the test suite on Linux, macOS and Windows, each with stable Rust (1.100 when this was written) and with 1.85, and runs the in-process tests under Miri on Linux.
- **Kernel backend**: CI runs it end to end on ext4 and on XFS, on GitHub's Ubuntu runner (kernel 7.0, the stock `dm-log-writes` and `dm-flakey` modules), with torn writes and a second power cut during recovery. In [one run](https://github.com/jamesgober/outage/actions/runs/48412723562) a careful log passed every state checked (121 on ext4 and 1,331 more after a second crash; 69 on XFS, where a check that only reads left recovery nothing to cut), a log that never syncs its file was caught at its first acknowledgement on both, a page overwritten in place was caught by a torn write on both, and a recovery that empties its journal too early passed while recovery was not cut and was caught by a second crash on both (the careful one passed 3,835 second crashes on ext4 and 2,503 on XFS). It has not run on any other file system, or on real hardware.
- **A device that fails**: in the same run a careful log stopped at the failure, with `dm-flakey` and with `dm-error`, and a log that ignores a failed sync was caught, on both file systems. A sync tried again once the device was back returned `Ok` and the block still held the old value, on ext4 and on XFS. That is one kernel; the test prints what it sees and passes either way.
- **Strict rule against a real file system**: on that runner a log that never syncs its directory passed every state checked, on ext4 and on XFS. The in-process strict rule fails it. That is the gap between what POSIX promises and what those two file systems did, and the reason there are two backends.
- **Planted bugs**: stores with a missing fsync, a missing directory sync, a rename before the data sync, an in-place page update that can tear, an ignored sync error, a sync tried again after it failed, two name changes under one directory sync, a file cut and written again, and a recovery that empties its journal before syncing what it rebuilt are each caught; the careful version of each store passes every state of the model (`tests/planted_bugs.rs`). The last one passes when recovery is not cut and is caught only by a second crash. An hour of seeded rounds over these stores, with the workload size, the model and the budget drawn from the seed, found no careful store failing, no run that was not repeatable and no failure that did not replay (`examples/soak.rs`).
- **Three findings in a published crate**: [cases/wal-db](cases/wal-db/) reruns them with one command. A `truncate_after` in wal-db 1.4.0 returned without having flushed anything on Windows, and 1.4.1 passes. After a failed sync and a reopen, wal-db 1.5.0 acknowledged a record behind one that was not on the disk, and 1.6.0 passes. In 1.6.0 on Unix the name of a segmented log's directory could be left unflushed, and 1.6.1 passes. The page says what was shown and what was not: nobody demonstrated loss on a real NTFS disk for the first, the second was shown in process, with a failpoint failing the sync, not on a device that fails under a real file system, and the third was shown in process under the strict name rule, on no real file system.
- **A crate that runs its own crash tests on it**: from [1.8.0](https://github.com/jamesgober/wal-db/releases/tag/v1.8.0), wal-db builds its real stores on the simulated disk with `--cfg outage` and opens the log on every state a power cut could leave. Its notes for that release name two bugs those tests found: on Windows `truncate_before` returned before its new head was durable, and a strict open refused a segmented log after a power cut during an append that spans two segments. Both rest on the in-process model; no power was cut to a real disk.
- **A crate that cannot be shimmed**: [cases/store-io](cases/store-io/) runs store-io 0.6.1 from crates.io, unchanged, on the kernel backend. store-io writes with direct I/O through io_uring, which the in-process backend cannot see. CI runs it on ext4 and on XFS on every push, with torn writes, a second power cut during the writable open, and a device that fails part-way. In one run every state checked passed: 739 on ext4 and 493 on XFS, 4,000 more on each after a second crash, and every run of the sweep with a failing device. The page lists what the run leaves out.
- **A survey of published crates**: [docs/SURVEY.md](docs/SURVEY.md) is the kernel backend pointed at redb, fjall, okaywal, SQLite, sled 0.34.7 and four crates of mine, as published, on ext4 and XFS. Nine of the ten configurations pass; sled 0.34.7 reproduces a known, open upstream report. One small workload each, whole writes and one power cut, so read the page's limits with its table.

**Not in this version**:
- more than one crash during recovery;
- a device that fails one request in many.

---

## **Documentation & Resources**

### **Documentation**
- **[Documentation Index](docs/README.md)** - where everything is
- **[Crash Model](docs/CRASH-MODEL.md)** - the rules of each backend, with what each leaves out
- **[API Reference](docs/API.md)** - every public item, with examples
- **[Architecture](docs/ARCHITECTURE.md)** - the modules and what happens during one run
- **[Performance](docs/PERFORMANCE.md)** - states a second, measured, with the command to measure them again
- **[Platform Notes](docs/PLATFORM-NOTES.md)** - what runs on Linux, macOS and Windows, and what the kernel backend needs
- **[Security](docs/SECURITY.md)** - what the kernel backend runs as root, and what a run leaves behind
- **[What 1.0 Would Freeze](docs/STABILITY-1.0.md)** - the names and behaviour a 1.0 would hold to, how the open calls were settled, and what 1.0 still waits for

### **External Resources**
- **[API Documentation](https://docs.rs/outage)** - rustdoc
- **[Examples Directory](examples/)** - `quick_start`, `planted_bugs` and `soak`

### **Getting Started Guides**
- **[Quick start](examples/quick_start.rs)** - the example above as a program
- **[Planted bugs](examples/planted_bugs.rs)** - nine broken stores and what outage reports for each
- **[Three real findings](cases/wal-db/)** - wal-db 1.4.0 and 1.4.1, 1.5.0 and 1.6.0, then 1.6.0 and 1.6.1, from crates.io, rerun with one command
- **[A crate with its own I/O](cases/store-io/)** - store-io 0.6.1 from crates.io on the kernel backend
- **[Survey](docs/SURVEY.md)** - the kernel backend against nine published storage crates, on ext4 and XFS

---

### **Troubleshooting**

<details>
  <summary><b>Every scenario fails with "the name change did not reach the disk"?</b></summary>
    <p>The code never syncs the directory after creating or renaming a file. If that is deliberate (the standard library cannot sync a directory on Windows), run with <code>Model::ordered()</code>. Otherwise sync the directory: open it and call <code>sync_all</code>.</p>
</details>

<details>
  <summary><b>The run fails with "the check fails on the final disk without any crash"?</b></summary>
    <p>The check rejects the disk the workload left behind with no crash at all, so no crash state would mean anything. Either the check is too strict or the workload pushed an acknowledgement for something the store did not do.</p>
</details>

<details>
  <summary><b>The report says "a crash during recovery" and the store looks right?</b></summary>
    <p>The check ran twice: once on a crash state, and again after a second crash cut what the first run wrote. If the check itself leaves something behind (a lock file, a scratch file it refuses to overwrite), the second run trips over it. Make the check accept what its own interrupted run left, or call <code>without_recovery_crashes()</code>. If the writes are the store's own recovery, the report is about the store.</p>
</details>

<details>
  <summary><b>The store cannot find files that the workload just created?</b></summary>
    <p>Something reaches the file system without going through <code>outage::fs</code>: a <code>Path::exists</code> or <code>Path::is_dir</code>, a second <code>use std::fs</code>, or a dependency that opens files itself. Those calls see the real file system, where the simulated disk's directory does not exist.</p>
</details>

<details>
  <summary><b>The run takes too long, or the report says "a bounded sample"?</b></summary>
    <p>The number of states grows with every unsynced block. Lower <code>Budget::new(per_point, total)</code>, shorten the workload, or raise the block size. "A bounded sample" means a budget cut the exploration at one crash point or more; it is not a failure, and it is not every state either. If the report also says "crash points not reached", the total was smaller than the number of crash points and some were not checked at all: raise the total.</p>
</details>

<details>
  <summary><b>The kernel backend fails at <code>modprobe dm-log-writes</code>?</b></summary>
    <p>The module is not built for every kernel. On Ubuntu it is in the <code>linux-modules-extra</code> package for the running kernel.</p>
</details>

---

### **Version Compatibility**
- **Rust**: 1.85+ (2024 edition)
- **Platforms**: the in-process backend has no platform-specific code beyond the standard positioned-I/O traits; the kernel backend is Linux only
- **API Stability**: pre-1.0. Every public name is now on the list of what is meant to stay until 1.0, in the [API reference](docs/API.md#what-is-settled)

### **Development Setup**
```bash
git clone https://github.com/jamesgober/outage.git
cd outage
cargo test
cargo run --example planted_bugs
cargo clippy --all-targets -- -D warnings
```

## **Contributing**

Bug reports are most useful with the report outage printed and the seed. Before a pull request: `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings` and `cargo test` must be clean.

<hr>

<div id="license">
    <h2>License</h2>
    <p><b>outage</b> is dual-licensed under either of:</p>
    <ul>
        <li><b>Apache License, Version 2.0</b> &mdash; see <a href="./LICENSE-APACHE" title="Apache-2.0 License">LICENSE-APACHE</a> or <a href="http://www.apache.org/licenses/LICENSE-2.0" title="Apache-2.0 License" target="_blank">apache.org/licenses/LICENSE-2.0</a></li>
        <li><b>MIT License</b> &mdash; see <a href="./LICENSE-MIT" title="MIT License">LICENSE-MIT</a> or <a href="https://opensource.org/licenses/MIT" title="MIT License" target="_blank">opensource.org/licenses/MIT</a></li>
    </ul>
    <p>at your option.</p>
    <h3>Contribution</h3>
    <p>Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in <b>outage</b> by you, as defined in the Apache-2.0 license, shall be dual-licensed as above, without any additional terms or conditions.</p>
    <p>Unless required by applicable law or agreed to in writing, software distributed under the Licenses is distributed on an <b>"AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND</b>, either express or implied.</p>
</div>

<div align="center">
  <h2></h2>
  <sup>COPYRIGHT <small>&copy;</small> 2026 <strong>JAMES GOBER.</strong></sup>
</div>
