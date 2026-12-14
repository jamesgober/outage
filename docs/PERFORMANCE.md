<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>outage</b>
    <br>
    <sub><sup>PERFORMANCE</sup></sub>
</h1>
<div align="center">
    <sup>
        <a href="../README.md" title="Project Home"><b>HOME</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./README.md" title="Documentation"><b>DOCS</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./API.md" title="API Reference"><b>API</b></a>
    </sup>
</div>

<br>

How many crash states a run checks in a second, what that depends on, and how to measure it on your own machine. A crash test spends most of its time in the check, which is your code, so these numbers are a ceiling for a small check and a guide for the rest.

- [How it was measured](#how-it-was-measured)
- [In-process backend](#in-process-backend)
  - [Against the size of the store](#against-the-size-of-the-store)
  - [Against the length of the workload](#against-the-length-of-the-workload)
  - [Against what is not yet synced](#against-what-is-not-yet-synced)
  - [Memory](#memory)
- [Kernel backend](#kernel-backend)
- [What to do with a slow test](#what-to-do-with-a-slow-test)

## How it was measured

```bash
cargo bench --bench states
cargo bench --bench states -- 1 16 64 256 1024    # store sizes in MiB
```

`benches/states.rs` is a plain program with no harness. It prints wall-clock time for whole runs of `Outage::run`, the workload and the check included.

The numbers below are the middle one of three runs on 2026-12-10: an AMD Ryzen 9 9950X3D, 128 GB of memory, Windows 11, Rust 1.100, the release profile. A run uses one thread. The machine was doing other work at the time, and the three runs agreed to within a few percent.

## In-process backend

### Against the size of the store

The workload writes the store's size to one file and syncs it, then appends 64 records of 2 KiB, syncing and acknowledging each. That gives about 1,870 states. Two checks are timed: one that reads only the 64 records, as a store with a checkpoint would, and one that reads the whole file.

| Store | States | Check reads the records | Check reads the whole file |
|---|---|---|---|
| 1 MiB | 1,870 | 44,955 states a second | 5,653 states a second |
| 16 MiB | 1,867 | 29,419 | 2,048 |
| 64 MiB | 1,872 | 13,254 | 431 |
| 256 MiB | 1,869 | 3,831 | 108 |

Synced data is not copied for a state: a file is held in 64 KiB pieces, in groups of 64, and a state shares every piece and every group it did not change. The times are for the whole run, so the larger rows also carry the workload writing the store once. With the check that reads the records, a run at 256 MiB comes to 0.26 ms a state against 0.02 ms at 1 MiB. A check that reads the whole store pays for the reading, 10 ms a state at 256 MiB, and that is the check's own time.

### Against the length of the workload

A 1 MiB store, then the given number of 2 KiB records, each synced and acknowledged, with the check that reads the records.

| Records | States checked | Seconds | States a second |
|---|---|---|---|
| 64 | 1,870 | 0.04 | 44,579 |
| 256 | 7,509 | 0.25 | 30,274 |
| 1,024 | 19,999 | 1.53 | 13,089 |
| 4,096 | 19,999 | 5.28 | 3,791 |

The last two rows stop at the default total of 20,000 checks, spread over the whole workload. The rate falls because the check reads more records as the file grows, not because a state costs more to build.

### Against what is not yet synced

One write of the given size, never synced, and 200 states asked for at the crash point after it, with a check that only reads the file's length.

| Unsynced | Time for one state |
|---|---|
| 1 MiB | 0.85 ms |
| 8 MiB | 4.76 ms |
| 32 MiB | 17.18 ms |

This is the one cost that is the model's own. Every block that is pending is a choice, and a state is built from those choices, so a state costs about half a millisecond for each MiB that is pending at the crash point. A store that syncs every few kilobytes never sees it. A store that writes tens of megabytes between syncs gets some dozens of states a second, and the default budget of 20,000 checks then takes minutes.

### Memory

The simulated disk holds a file's bytes once, shared between the live disk, the durable disk and every state. The record of the workload holds each write's bytes once more. So a run needs about twice what the workload writes: the 256 MiB row above peaked at 521 MiB.

A file on a simulated disk is limited to 4 GiB.

## Kernel backend

Each state is a sparse copy of the device image, a mount (with the file system's journal replay), the check, and an unmount. That is far more than the in-process backend spends, and it does not depend much on the store.

One measurement, from CI on GitHub's hosted Ubuntu runner with a 512 MiB device, running the [store-io case](../cases/store-io/README.md) with a second crash during recovery:

| File system | States checked | Time | States a second |
|---|---|---|---|
| ext4 | 4,703 | 10 min 31 s | 7.5 |
| XFS | 4,486 | 9 min 42 s | 7.7 |

The times are for the whole step, the workload included, in [one run](https://github.com/jamesgober/outage/actions/runs/49291445814) on the code that is outage 0.9.4. They move with the runner as much as with anything: two earlier runs had ext4 at 6.5 and 8.0 states a second, and XFS at 7.0 and 5.1. Plan a kernel-backend test by its budget: a thousand states are between two and three and a half minutes.

## What to do with a slow test

- **Make the check read less.** A check that opens the store and reads everything is the usual cost. If the store has a checkpoint, a check that starts from it is what a real recovery does anyway.
- **Keep the workload small.** A crash test does not need much data. It needs every kind of operation the store does: a rollover, a compaction, a truncation. A few of each is enough.
- **Give the budget where it matters.** `Budget::new(per_point, total)` bounds one crash point and the whole run. A total too small for the run is spread over every crash point, and the report says how many crash points got none.
- **Use `Budget::exhaustive()` only on small workloads.** The number of states at least doubles with every block that is pending at a crash point.
- **Run the long version somewhere else.** A short budget on every push and a long one nightly find the same bugs at different speeds.
