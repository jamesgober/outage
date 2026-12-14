# store-io 0.6.1: its crash scenario on the kernel backend

[store-io](https://crates.io/crates/store-io) is my storage I/O crate: durable appends, pages and slots in one container file, written with direct I/O. This folder runs it through outage as it is published. Version 0.6.1 comes from crates.io, pinned, with no patch and no feature switched on; `Cargo.lock` pins everything under it.

```bash
# The workload and its check with no power cut. Linux, macOS, Windows.
cargo run --manifest-path cases/store-io/Cargo.toml -- dry

# Every crash state. Linux, root or passwordless sudo, the dm-log-writes module.
cargo run --release --manifest-path cases/store-io/Cargo.toml -- \
  kernel --fs ext4 --work /tmp/outage-store-io --mount /mnt/outage

# The same workload on a device that fails part-way. Also needs dm-flakey.
cargo run --release --manifest-path cases/store-io/Cargo.toml -- \
  faults --fs ext4 --work /tmp/outage-store-io --mount /mnt/outage
```

`--fs xfs` runs the same on XFS.

## Why the kernel backend

outage's in-process backend sees a file call only when it goes through `outage::fs`. store-io has none to route there. It opens its container for direct I/O and writes through io_uring on Linux, through I/O completion ports on Windows and with `pwrite` and `F_FULLFSYNC` on macOS, all from its own platform layer. There is no `use std::fs` to swap.

The simulated disk could only be reached by writing another platform layer for store-io on top of `outage::fs`. That would test the new layer, not the code that ships. store-io's engine already has a deterministic simulator of its own for that kind of test.

The kernel backend needs nothing from the code under test. The workload runs on a real file system on a `dm-log-writes` device, with whatever I/O it uses, and the states are rebuilt from what reached the block device. So that is the backend this case uses, and the crash states exist on Linux only.

## What it runs

The workload and the rules of the check are the ones of store-io's own crash test (`tests/crash.rs` in the 0.6.1 package). One store, and in order:

- four rounds of: six durable appends one at a time, a batch of eight appends under one barrier, four durable page writes, one slot commit;
- changes to the region table: a region provisioned with room to grow, grown within it, a second region provisioned, grown by a new extent, recycled, and the first one released;
- a submitter with six durable appends and six plain ones, the plain ones made durable by one store-wide barrier;
- a repair: the container file is cut short into the second region's new extent, the store is reopened for writing and finds that region unavailable, and repairs it away.

The workload pushes 109 values to outage. An acknowledgement goes in after each thing store-io reports durable. Before a slot commit and before each change to the region table an attempt goes in as well, because a power cut during the change may leave it done or not done, and the check has to accept both.

The check runs on every crash state:

1. The store opens read-only.
2. Every acknowledged record and page reads back byte for byte. The slot holds its last acknowledged value, or the value of a commit attempted after it. Each changed region is as last acknowledged, or as the change attempted after it makes it. No other region is unavailable and the store is not frozen.
3. The store opens for writing, the way a program coming back after a power cut would open it, and step 2 is checked again.

Step 3 is not in store-io's own test. Each state here is a fresh copy of the device, so a writable open costs nothing and cannot disturb the next state.

The writable open writes: it is the store's recovery. Those writes are logged and cut as well, so a state can be the device after a second power cut, part-way through recovery. The check then runs on that state from step 1.

`faults` is the same workload and the same check on a device that stops working. It runs the workload once for every fourth value it pushes and fails the device right after that push, first every write and flush (`dm-flakey`), then every request (`dm-error`). From there store-io may return errors, and the workload stops at the first one. What it had acknowledged before has to be on the device in every state from the failure on.

## The result

One run, on GitHub's `ubuntu-26.04` runner, kernel 7.0, Rust 1.100.1: [run 49291445814](https://github.com/jamesgober/outage/actions/runs/49291445814), 2026-12-14, on the code that is outage 0.9.4. store-io chose io_uring there.

A power cut, writes torn at 4,096-byte boundaries:

| File system | Crash states checked | Crash points | Log entries | More after a second crash | Outcome |
|---|---|---|---|---|---|
| ext4 | 703 | 325 | 951 | 4,000 at 3,348 points inside recovery | passes |
| XFS | 486 | 296 | 874 | 4,000 at 3,787 points inside recovery | passes |

A device that fails, one run for every fourth of the 109 pushes:

| File system | What fails | Runs | Crash states from the failure on | More after a second crash | Outcome |
|---|---|---|---|---|---|
| ext4 | every write and flush | 28 | 99 | 1,120 | passes |
| ext4 | every request | 28 | 106 | 1,120 | passes |
| XFS | every write and flush | 28 | 99 | 1,111 | passes |
| XFS | every request | 28 | 106 | 1,111 | passes |

Every state passed both opens. The second crashes are a bounded sample: 4,000 states in the first table, up to 40 for each run in the second. The counts depend on when the file system wrote things back, so another run will not match them exactly. They are also a little lower than a run before outage 0.9.3 gave for the same log: since then a choice of cached writes that is the device after one of those writes is checked once, not twice. A run of 2026-12-09 had 739 states on ext4 and 493 on XFS, and the same outcome in every row.

In the same run `dry` passed on Linux (io_uring), on macOS (one system call per operation) and on Windows (I/O completion ports).

## What it covers

- store-io's Linux write path as published: direct I/O through io_uring. The workload prints the interface store-io chose and why, so the job log says which one ran.
- ext4 and XFS, on the kernel of GitHub's Ubuntu runner.
- The device as it stood after every logged write, flush, FUA write and mark, from the store's creation on, and for each run of writes still in the device's cache before a flush, up to 64 of the states that keep only some of them.
- Torn writes: each write also cut short at up to three 4,096-byte boundaries.
- The file system's own journal replay on every one of those states: each is mounted the way it would be after a power cut.
- A second power cut, during the writable open of a state that passed: up to 4,000 such states in a run, spread evenly over the first crash states.
- A device that fails after a push and does not come back, with `dm-flakey` and with `dm-error`: store-io has to stop, and what it acknowledged has to be there.

## What it does not cover

- **The Windows and macOS write paths.** `dry` runs there and shows the workload and the check agree. No crash state is built on either.
- **The path store-io takes on a device it trusts.** The device here is a loop device on a virtual machine, which store-io refuses to call durable. The case uses store-io's labelled override, and under it store-io uses its most conservative primitive. The cheaper paths it takes with evidence about the device did not run.
- **Every second crash.** The second crashes are a sample with a budget, and the recovery that follows one is not cut again.
- **Tears inside a 4,096-byte block.** `--block 512` cuts finer. It also cuts the file system's own blocks, and a file system that then does not mount is reported as a failing state.
- **A device that fails one request in many, or comes back.** Here it fails whole, from one push on.
- **A drive that acknowledges a flush and loses the data anyway.**
- **Other workloads.** This is one workload of about a hundred steps. A pass means no state built from it breaks the rule. It is not a proof about store-io.

## In CI

Three jobs in the `CI` workflow run this folder on every push:

- `Case (store-io, no power cut)` on Linux, macOS and Windows: format, clippy, `dry`.
- `Case (store-io, dm-log-writes)` on ext4 and on XFS: `kernel`, with the report in the job summary. A run that checked no state fails.
- `Case (store-io, a device that fails)` on ext4 and on XFS: `faults --step 4`, with its two lines in the job summary.

If a state ever fails there, the job fails and says so, and the report goes to an encrypted artifact instead of the log. A failure would be a durability bug in a published crate. It gets fixed in store-io before the details are printed in public.

## What outage does and what the case does

`src/main.rs` holds the workload, the acknowledgement type and the check. The device, the marks in the log, the log reader, the states and the report are outage's:

```rust
let report = Outage::new()
    .kernel(Kernel::new(work, mount).file_system(fs).subsets(64))
    .recovery(Budget::new(8, 4_000))
    .run(workload, check)?;
```

`dry` is `outage::dry_run(dir, workload, check)` with the same two functions.
