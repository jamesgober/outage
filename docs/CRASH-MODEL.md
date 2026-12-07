<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>outage</b>
    <br>
    <sub><sup>CRASH MODEL</sup></sub>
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

A pass from outage means: no explored state of the model breaks the rule "what was acknowledged before the crash is still there and intact". This page is the model. Read it before trusting a pass or a failure.

- [What is checked](#what-is-checked)
- [In-process backend](#in-process-backend)
  - [Recorded operations](#recorded-operations)
  - [Crash points](#crash-points)
  - [Blocks](#blocks)
  - [Length](#length)
  - [File sync](#file-sync)
  - [Names, strict rule](#names-strict-rule)
  - [Names, ordered rule](#names-ordered-rule)
  - [Which states are explored](#which-states-are-explored)
  - [A second crash, during recovery](#a-second-crash-during-recovery)
  - [What a failure report is](#what-a-failure-report-is)
  - [What the in-process backend cannot model](#what-the-in-process-backend-cannot-model)
- [Kernel backend](#kernel-backend)
  - [What the log holds](#what-the-log-holds)
  - [States](#states)
  - [What the kernel backend does not cover](#what-the-kernel-backend-does-not-cover)
- [By platform](#by-platform)
- [No backend covers](#no-backend-covers)

## What is checked

The workload pushes an acknowledgement each time the store reports something durable. The check is run on a crash state with the acknowledgements pushed before the crash, and decides whether they hold. outage decides nothing about the store's format; it only produces states and counts what was acknowledged.

Two consequences:

- Crash points before the first acknowledgement are not checked. Push one as soon as the store exists.
- Before any crash state, the check is run on the final disk with every acknowledgement. If that fails, the run stops: the workload and the check disagree, and no crash state would mean anything.

The check usually reopens the store, and reopening is the store's recovery. If recovery writes to the disk, the in-process backend treats those writes as a second workload and cuts them as well: see [A second crash, during recovery](#a-second-crash-during-recovery). So the check can run twice on what is almost the same disk, and it must not take what its own interrupted run left behind for damage.

A check can be more than "these records exist". Push a value before an operation as well as after it ("about to replace X by Y", "replaced") and the check can accept either outcome while the operation is in flight and exactly one afterwards.

## In-process backend

The disk is simulated in memory. It behaves the same on Linux, macOS and Windows, with POSIX name semantics on every host: renaming over an open file and removing an open file succeed.

It has a **live** state, which the running code reads back, and a **durable** state, which is certainly on the media. Every recorded operation is applied to the live state at once and stays **pending** until a sync covers it.

### Recorded operations

`write(file, offset, bytes)`, `set_len(file, length)` (opening with `truncate` is a `set_len` to 0), `create`, `mkdir`, `unlink`, `rmdir`, `rename` (replacing a file at the destination), `sync` of a file, `sync` of a directory, and each acknowledgement.

Reads are not recorded. A zero-length write and a `set_len` to the current length record nothing.

### Crash points

A crash point is a position in the recorded sequence: everything before it happened, nothing after it did. Every position from the first acknowledgement on is a crash point. A crash in the middle of one write is covered by the block rule: the write is pending at the crash point after it, and any part of it may be missing.

### Blocks

A file is a sequence of blocks of `block` bytes (512 by default, `Model::block`), aligned to file offsets. At a crash, each block independently holds what it held after some number of the pending operations that touch it: none of them, all of them, or any prefix in between.

This is what a page cache or a drive's write cache can produce: a block is written back as it stood at some moment. Without separate cases it gives:

- **a lost write**: none of its blocks advance;
- **a torn write**: some of its blocks advance and others do not, in any combination, not only "the first n";
- **reordering**: a later write's blocks reach the media and an earlier write's do not, when they are different blocks.

It excludes one thing on purpose: a later write to a block surviving without an earlier write to the same block. A model that keeps "any subset of unsynced writes" produces that state. No cache does, because a cache holds one version of a block, the newest.

A block is the unit that is written whole or not at all. Real devices have 512-byte or 4096-byte sectors; set the size the store assumes. With `block(1)` every byte is its own block and a write can tear anywhere, which no sector-atomic device does but which makes no assumption at all.

### Length

A file's length is what it was after some prefix of its pending operations, chosen independently of its blocks. So a file can have its new length and none of the new bytes (they read as zero), or all of the new bytes and its old length (they are cut off).

Bytes inside the chosen length that no surviving write covers read as zero. Stale or garbage bytes are not modelled (see below).

### File sync

`sync_all` and `sync_data` on a file make every pending operation of that file durable: its blocks and its length. They say nothing about any other file, and under the strict rule nothing about the file's own name.

The two calls are not distinguished. They differ in real systems by timestamps and permissions, which the simulated disk does not have.

A sync that fails through a failpoint records nothing: the file's operations stay pending. (Some kernels drop the dirty pages after a failed fsync; here the writes may still survive or be lost, which covers both outcomes.)

### Names, strict rule

The default, `Names::Strict`.

A create, unlink, rename, mkdir or rmdir is pending until the directory that holds the name is synced, by opening the directory and calling `sync_all`. For a rename between two directories that is the destination directory.

At a crash each directory keeps a prefix, in order, of its own pending name changes, independently of every other directory and of all file data.

A rename is one change. The crash state has the old arrangement or the new one, never both names for the file and never neither. A rename over an existing file leaves the old file or the new file under the name.

A file whose name did not survive does not exist in the crash state, whatever was synced through its handle. A directory whose own name did not survive takes everything in it along.

This is what POSIX promises and no more. Many file systems do more, so a failure under this rule may not reproduce on a given machine. It is still code that relies on something no standard promises, and syncing the directory fixes it. The kernel backend shows what one real file system does with the same workload; `tests/kernel.rs` has a case that prints exactly that for a file whose directory is never synced.

Not explored under this rule: a state where a rename between directories is decided by a sync of the source directory alone.

### Names, ordered rule

`Names::Ordered`.

All pending name changes, in every directory, form one sequence. A sync of any file or directory makes every earlier name change durable. A crash keeps a prefix of the rest.

This is how a file system behaves that journals its metadata in order and commits the journal on every sync. Use it for code that has no way to sync a directory. On Windows the standard library refuses to open a directory as a file, so code built on it cannot.

outage does not claim that NTFS, APFS or any other file system follows exactly this rule.

### Which states are explored

At a crash point the choices are independent: one per touched block (how many of its pending operations it keeps), one per file whose length is pending, one per directory with pending name changes (strict) or one for all name changes (ordered). The number of states is the product of the choices.

- If the product fits `Budget::per_point` (64 by default), every state at that crash point is checked.
- Otherwise a fixed list is checked first: nothing kept; everything kept; data without names; names without data; names and lengths without bytes; then, for each pending operation from the newest back, that operation alone lost, that operation alone kept, and for a write over several blocks its first, middle and last block boundary as a tear, head kept and tail kept. Seeded random states fill the rest of the budget.
- `Budget::total` (20,000 by default) bounds the checks of a whole run.
- Two states with the same files, bytes and names, checked against the same acknowledgements, are checked once.

`Budget::exhaustive()` lifts both bounds. `Report::exhaustive` is `true` only when every state at every crash point was checked.

Everything depends on the recorded sequence and the seed alone.

### A second crash, during recovery

A store that repairs itself when it is opened writes during recovery: it cuts a torn tail off, rebuilds an index, folds a journal into a data file. Those writes can be interrupted by a second power cut, and the store has to come back from that too.

When the check passes on a crash state of the workload, the operations it did on that state were recorded like the workload's. outage then starts from that crash state as the durable disk, takes the check's operations as pending in the order they happened, and applies the same rules as above: blocks, length, file sync, names. Each state this gives is a disk a second crash could leave. The check runs on it with the same acknowledgements as before, because nothing new was acknowledged in between.

- **Crash points.** After each of recovery's writes, length changes and name changes. A crash just after a sync leaves nothing that a crash at the point before it could not, so syncs are not crash points of their own.
- **A check that only reads** records nothing, has no second crash, and costs nothing more.
- **Budget.** `Outage::recovery(Budget)`: `per_point` bounds the states at one crash point inside recovery, `total` bounds these checks over the whole run. The default is 16 and 20,000. The total is spread evenly over the workload's crash states, so it is not spent on the first ones: each state gets an equal share of what is left, and when the share does not cover all of its second crashes, a seeded shuffle picks which are checked.
- **Duplicates.** A second-crash state with the same files, bytes and names as a state already checked against the same acknowledgements is not checked again. A second crash that takes everything recovery did is the first state itself.
- **One level.** The recovery that runs after the second crash is not cut again.
- **Off switch.** `Outage::without_recovery_crashes()` runs the check once per state, as version 0.1 did.

`Report::recovery_states_checked` and `Report::recovery_crash_points` count this work. `Report::recovery_exhaustive` is `true` only when every state of the workload had every one of its second crashes checked.

A failure found this way says so. It reports the first crash (which passed), the point inside recovery where the second crash came, what the second crash took of recovery's pending operations, and both sequences of operations. The second crash is reduced the same way as a first one. The first crash is reduced as far as recovery still does the same operations and the same second crash still fails.

What this does not cover: recovery that is correct for one second crash and wrong for two; and the kernel backend, where the check still runs once per state.

### What a failure report is

Crash points are walked in order, so the reported one is the earliest at which an explored state fails. The failing state is then reduced: what the crash took is restored piece by piece, first a file at a time and then one choice at a time, and a restoration is kept if the check still fails. The report lists the losses that are left.

That is the shortest prefix of the recorded operations and a set of losses at its end, none of which can be dropped on its own. It is not the smallest possible workload: outage cannot take operations out of the middle of what the store did.

`Failure::replay` names the state as it was first found. `Outage::replay` with the same seed, model and budgets runs that one state again. For a failure with a second crash it names both: `Replay::new(point, state).during_recovery(point, state)`.

### What the in-process backend cannot model

- I/O that does not go through `outage::fs`: memory-mapped files, io_uring, IOCP, direct I/O through raw descriptors or handles, and writes by another process.
- `Path::exists`, `Path::is_dir`, `Path::metadata` and the like, which call `std::fs` directly.
- Async file APIs.
- A directory that keeps a later name change without an earlier one of its own, as a file system without ordered metadata could.
- A tear inside a block.
- Stale or garbage bytes in a grown file, as a file system that exposes unwritten blocks could show.
- Hard links, symbolic links, permissions, timestamps, file locks.
- Windows sharing rules.
- A crash during the recovery that follows a second crash. One level of crash during recovery is explored, not two.
- Thread interleavings. Operations are recorded in the order the disk saw them. A workload that writes from several threads may record a different order on another run; the states of one recorded order are repeatable.

## Kernel backend

Linux only. The workload runs on a real ext4 or XFS file system mounted on a `log-writes` device-mapper target over two loop devices. Nothing in the code under test is replaced.

### What the log holds

The `log-writes` target records, in order:

- a FUA write when it completes;
- any other write at the next flush (until then a power cut could lose it);
- every flush;
- each acknowledgement, as a mark, at once.

So the log up to a mark holds only what a power cut at that moment would keep.

### States

From the first acknowledgement's mark on:

- **After every entry.** The device with the log applied up to and including that entry: every write, flush, FUA write and mark.
- **Subsets of cached writes.** Writes that are not FUA are logged as a run just before the flush that makes them durable. A crash before that flush can keep any of them. For each run, the device with only some of its writes applied, in log order: every proper subset when they fit `Kernel::subsets`, otherwise each write alone, all but each one, then seeded random subsets up to the cap.
- **Tears** (off by default, `Kernel::tears`). A cached write cut short at its first, middle or last sector boundary, with everything before it and nothing after it.

Each state is a copy of the device image, mounted with `mount -o loop`. The file system replays its journal as it would after a power cut, and the check runs on the mount.

The reader and the replay do not need the device: `Log::open` and `Replayer::run` work on a log file from anywhere, on any platform, with a mount step of the caller's own.

### What the kernel backend does not cover

- File systems other than the one the test ran on.
- How a physical device differs from a loop device.
- A tear inside one logged write, unless `tears` is set; a tear inside a sector, never.
- Injected device errors. A `dm-error` or `dm-flakey` scenario is not part of this version.
- A crash during recovery. On this backend the check runs once per state and its own writes are not cut.

## By platform

| | In-process backend | Kernel backend |
|---|---|---|
| Linux | yes, the abstract model above | yes: ext4 or XFS, needs root and the `dm-log-writes` module |
| macOS | yes, the abstract model above | no |
| Windows | yes, the abstract model above | no |

The in-process model is the same everywhere. What differs by platform is the code under test: a store that syncs directories on Unix and skips it on Windows is a different program on each, and should be run under the strict rule on one and the ordered rule on the other.

## No backend covers

- **A drive that lies about a flush.** A device that acknowledges a flush and then loses the data is found only by cutting real power to real hardware, many times.
- **Bit rot, misdirected writes, latent sector errors.**
- **What happens after the store has recovered.** The check sees the store as recovery left it, and on the in-process backend as a second crash during recovery left it. Nothing runs the store further from there.
